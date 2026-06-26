# ToolAdapter 抽象 + 语义按需加载 设计 (SP1)

**状态:** 设计评审中
**日期:** 2026-06-26
**分解:** 本 spec 是三个子项目中的 SP1。SP2(统一安全拦截层:委派/审计/路径过滤)与 SP3(网络 transport 加固)各自立 spec。

**目标(一句话):** 把所有来源的工具/技能标准化注册进一个可检索索引,运行时由 Kernel 用确定性控制流 + 本地 embedding 语义检索**按需加载**相关子集给模型,而不是把全部工具塞进上下文。

**架构(2-3 句):** 工具来源统一抽象成 `ToolAdapter`(只负责发现+执行,绝不声明能力)。Kernel 拥有控制流:模型只产出"内容"(意图/选择/参数),所有"是否/还要不要/够没够"由 Kernel 用计数器和集合运算确定性裁决。复杂工作流打包成 Skill/学件,与工具同进一个语义索引;Skill 声明的工具是**请求子集(永不授权)**,实际可达是一串集合交集。

**技术栈:** Rust(agent-runtime / agent-core)、本地 llama.cpp(`--embedding` 常驻小模型)、sqlite 向量索引、现有 `ToolExecutor`/`CompositeExecutor`/`SkillManifest`/`DelegationGrant`。

---

## 0. 范围

**在 SP1 内:** `ToolAdapter` trait + Native/MCP 两个实现;本地 `CapabilityCatalog`;`SkillManifest` 扩展;embedding 索引 + 检索器;Kernel 确定性控制循环(预算账本 + 转移表);`search_tools` 元工具(= 检索器的一个 entry point)。

**不在 SP1 内(各自立 spec):** SDK/OpenAI/gRPC adapter(只在 trait 层预留,不实现);SP2 委派强制 + append-only 审计链 + 路径穿越过滤;SP3 `HttpMcpTransport` 127.0.0.1 绑定 + 请求签名。

**红线(贯穿,不可被任何描述层侵入):** 能力/风险/授权是 Kernel 所有;adapter、server、Skill manifest 都是**描述层/不可信**,只能"请求",不能"授予"。模型是无权限的规划器;**终止权、过滤权、预算权在 Kernel,不在模型。**

---

## A. 架构与组件

### A.1 主循环(Kernel 决策 / 模型生成 / 检索器召回 / 策略层过滤)

```
用户请求 → [Kernel] 建任务状态(loaded_axes=∅, ledger 初值)
   ↓
[模型] 产出结构化信号:IntentSignal { summary, required_capabilities:[粗轴] }   ← 契约①
   ↓
[Kernel] 两段闸门(确定性):
   required.is_empty()                    → 直接规划(trivial,不烧检索预算)
   required ⊄ loaded_axes ∧ budget>0      → 触发 Skill 检索
   else                                   → 用已加载能力规划
   ↓
[检索器] 向量召回 Skill 候选 ──→ [模型] 选 Skill / 或旁路②直接规划
   ↓
[检索器] 按 选中Skill.requested_tools(经 catalog 解析) 或 意图旁路 召回 Tool 候选
   ↓
[Kernel/策略层] 过滤(感知 via_skill):六项交集 = effective_tools(见 C.4)
   ↓
[模型] 选并调用 Tool → [Kernel] 检查结果(派生自 audit,非模型自述)
   ↓
[Kernel] 确定性转移:重试 / 重检索 / 结束(见 B.3)
```

### A.2 组件(6 个)

| 组件 | 职责 | 现状 |
|---|---|---|
| `ToolAdapter` trait | 标准化**注册**:`id()` + `discover()→DiscoveredTool`;**不声明能力** | 新建;Native/MCP 两实现 |
| 本地 `CapabilityCatalog` | 按(来源,工具)赋 capability/risk;标 `is_core`;`resolve()` 逻辑名→全名 | MCP 已有雏形(servers.json);扩展 |
| Skill/学件注册表 | `SkillManifest` 加 `requested_tools` / `capability_axes` / `retrieval_doc` | `skill.rs` 已有载体,扩字段 |
| Embedding 索引 + 检索器 | 注册时本地 embedding 向量化,sqlite 存,cosine 召回;`search_tools` 是它的一个 entry point | 新建 |
| Kernel 控制循环 | 预算账本 + 确定性转移 + 结果检查;`loaded_axes` 生命周期 | 扩 `AgentSession` |
| `CompositeExecutor`(执行) | 按来源路由工具调用 | 已有,复用 |

> `search_tools` **不是独立组件**:它调 `Retriever::retrieve_tools` + 走**同一条策略过滤**。首轮与中途同一套闸门,杜绝漂移。

### A.3 信任边界

模型的 `IntentSignal` / 检索 query / 选 Skill / 调 Tool 全是**请求(数据)**;Kernel + catalog + 策略层**裁决**。Skill 的 `requested_tools` 是请求子集,实际授权由 C.4 的交集决定。模型无法"加载"任何东西,只能"请求"。

---

## B. Kernel 确定性控制模型

**核心契约:** 凡"是否/还要不要/够没够" → Kernel 用**计数器 + 集合运算**算;凡"要什么/选哪个/怎么调" → 模型想。**没有任何控制分支由模型的语义输出决定** —— loop 不会因模型一句"我再搜搜看 / 我做完了"而发散或伪装终止。

### B.1 预算账本(Kernel 计数器,每任务)

```rust
pub struct BudgetLedger {
    pub step_budget: u32,      // 模型回合上限
    pub retrieval_budget: u32, // 检索轮上限(Skill+Tool 合计)
    pub retry_budget: u32,     // 工具报错重试上限
}
```

每次相应转移 `--`,且每次扣减都 **append 一个 trace 节点**(复用 `DispatchRecord` 形态)→ 控制历史全可审计(graph-as-trace),并直接喂 SP2 审计链。任一归零 → 强制进入终止节点。

### B.2 模型决策面(只剩 4 个"想",全是内容、非控制)

1. 产出 `IntentSignal { summary, required_capabilities }`(后者只能用受控粗轴枚举)
2. 从 Kernel 给的候选里选 Skill(或 `none`)
3. 产出工具调用参数
4. 产出最终答案

### B.3 确定性转移表(纯函数:状态 + 计数器 → 下一步)

| 决策点 | 确定性条件(集合差 / 计数器,非"模型觉得") | 动作 |
|---|---|---|
| 是否检索 Skill | `required.is_empty()` → 否;`required ⊄ loaded_axes ∧ retrieval_budget>0` → 是 | 见 A.1 两段闸门 |
| 是否检索 Tool | 选定 Skill 的 `resolve(requested_tools)` 未全加载 ∧ budget>0 | 检索,`retrieval_budget--` |
| **重试**(瞬时错) | 结果是**瞬时错误**(传输超时 / 5xx)∧ `retry_budget>0` | 重试同工具,`retry_budget--` |
| **重检索**(永久错) | 结果是**永久错误**(adapter 报"工具不存在 / 已下线") | 触发一次对账(D.3)+ 重检索,**不烧 retry_budget** |
| **重检索**(能力不足) | 结果**有效但** `required ⊄ loaded_axes` ∧ `retrieval_budget>0` | 重检索,`retrieval_budget--` |
| **结束** | `CompletionEvidence` 满足(**派生自 audit,非模型自述**)∨ 任一 budget==0 ∨ `step==0` | 终止节点,**记录原因** `Completed(evidence_ref) \| BudgetExhausted(which) \| StepExhausted` 并 append trace |

> **错误分类(修复 stale 烧预算)**:`execute()` 的错误必须区分 **transient**(超时/5xx → 重试)与 **permanent**(adapter 明确报工具不存在/已下线 → **不重试**,立刻对账 + 重检索)。否则 stale 工具会把 `retry_budget` 烧光才退出,而正确动作是立即重新发现。

---

## C. 数据模型与接口契约

### C.1 粗能力轴(Kernel 暴露给模型的**唯一**能力词表)

```rust
/// 暴露给模型声明意图的【粗轴】——故意不是 tool、不是 risk 等级。
/// 破解"模型要声明缺失能力就得先知道有哪些能力"的鸡生蛋:只暴露粗轴,细粒度 Kernel 私有裁决。
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CapabilityAxis { Read, Write, Network, Compute }
```

### C.2 结构化 intent 信号(契约①;纯请求)

```rust
#[derive(Deserialize)]
pub struct IntentSignal {
    pub summary: String,                            // 任务意图自由文本(内容)
    pub required_capabilities: Vec<CapabilityAxis>, // 只能从受控枚举选;空 = trivial
}
```

### C.3 SkillManifest 扩展

```rust
pub struct SkillManifest {
    // ...已有 id / checksum / description...
    /// requested subset, upper bound on intent, NOT a grant.
    /// 作者(不可信、可能第三方学件)写的"想用哪些工具",用【逻辑/裸名】(如 "pg_query")。
    /// 实际可达 = resolve(requested_tools) ∩ catalog ∩ delegation ∩ ceiling ∩ availability。只能收窄。
    pub requested_tools: Vec<String>,
    pub capability_axes: Vec<CapabilityAxis>, // 仅用于【检索】与 loaded_axes 累加;不参与 ceiling
    pub retrieval_doc: String,                // 注册时被 embedding
}
```

### C.4 实际授权 = 六项交集(描述层永不侵入安全层的形式化)

```
effective_tools(task, candidates, via_skill) =
      candidates                                   // 检索召回
    ∩ catalog_allowed                              // catalog 有【已知】capability 的工具;Unknown 默认不计入(fail-closed 剔除,见 C.6)
    ∩ delegation_envelope(task)                    // = task.grant.map_or(ALL, |g| g.tool_grants)
                                                   //   ↑ None → ALL(无委派=放开,不是空集!与其他项收窄语义相反,写死在公式层)
    ∩ { t | risk(t) ≤ ceiling(via_skill) }         // ceiling = if via_skill { High } else { Low }(常量,与 axes 无关)
    ∩ { t | adapter_of(t).is_live() }              // 可用性,call 前剔 stale
  [ ∩ resolve(skill.requested_tools) when via_skill ]  // 逻辑名→全名;requested 是交集算子之一,永不作授予源
```

`risk(t)` 来自 catalog,离散等级 `Low/Med/High`。**bypass(无 Skill)ceiling 恒 = Low** → 碰高危工具**必须**有 Skill 显式声明并被选中 → "有没有 Skill 背书"本身是一道风险闸门。

### C.5 ToolAdapter / DiscoveredTool(只管注册,绝不带 capability)

```rust
pub trait ToolAdapter {
    fn id(&self) -> &str;
    async fn discover(&self) -> Result<Vec<DiscoveredTool>, String>; // 全量快照(用于对账 diff)
    // 执行仍走现有 ToolExecutor / CompositeExecutor seam
}
pub struct DiscoveredTool {
    pub function_name: String,   // 命名空间化:"mcp:pg/pg_query" / "native/fs_read",防跨源撞名
    pub description: String,
    pub parameters_schema: Value,
    // 无 capability 字段:能力由本地 CapabilityCatalog 赋,绝不在此声明
}
```

### C.6 CapabilityCatalog(含 core 标记 + 名字解析)

```rust
impl CapabilityCatalog {
    fn capability_of(&self, function_name: &str) -> Option<ConnectorCapability>;
    // 返回 None = Unknown。Unknown 的处置(L3 审批等)是 SP2 dispatch 入口的职责,不是 SP1。
    // SP1 的 C.4 交集里,Unknown 默认【不计入 catalog_allowed】→ 默认剔除(fail-closed),保持纯同步过滤,
    // 不引入"等审批"这种异步暂停状态(那会破坏 B 节的同步确定性转移)。
    fn risk_of(&self, function_name: &str) -> Risk;
    fn is_core(&self, function_name: &str) -> bool;   // core = 见 D.6 定义
    /// 逻辑名 → 本地命名空间全名;未解析的丢弃 + append trace 节点(安全事件,见 D.4)
    fn resolve(&self, logical: &[String]) -> Vec<String>;
}
```

### C.7 索引 schema(sqlite;<~10k 工具暴力 cosine 足够)

```
tool_index (function_name PK, source, description, axes, embedding BLOB)
skill_index(skill_id PK, description, axes, requested_tools, embedding BLOB)
```

> `skill_index.requested_tools` 存的是作者写的**逻辑名**(`pg_query`),**绝不存 `resolve()` 结果** —— 解析依赖本地 catalog 当前状态(会变),固化进索引会在 catalog 更新后 stale。解析永远运行时做(D.4)。

### C.8 检索器(单组件,两 entry point 共用同一策略过滤)

```rust
impl Retriever {
    fn retrieve_skills(&self, q: &Embedding, k: usize) -> Vec<SkillId>;
    fn retrieve_tools(&self, q: &Embedding, within: Option<&[String]>, k: usize) -> Vec<String>;
}
// search_tools 元工具 = 调 retrieve_tools 的一个入口 + 同一条 filter(C.4),非独立路径
```

---

## D. 运行时与现有代码接合点

### D.1 `AgentSession` 控制状态 + `via_skill` 是 per-step 派生(不粘住)

```rust
struct TaskControl {
    loaded_axes: HashSet<CapabilityAxis>, // 每任务重置;随成功加载单调增长;绝不跨任务复用
    ledger: BudgetLedger,
}
fn ceiling(via_skill: bool) -> Risk { if via_skill { Risk::High } else { Risk::Low } }
```

> **`via_skill` 不进 `TaskControl`** —— 它是**每步派生值**:`via_skill = 本步工具检索是否经选中 Skill 召回`。每进入一次工具检索就**重算**。
> 反例(必须防):任务前面选过一次 Skill(via_skill=true, 加载了 Write 轴),后续某步走旁路。若 via_skill 是任务级粘性状态 → 旁路步继承 High ceiling → 正好绕过审查。所以:**via_skill per-step,旁路步必回落 Low**;`loaded_axes` 里有 Write 不影响 ceiling(ceiling 只看 via_skill,不看 axes)。

### D.2 `loaded_axes` 生命周期

任务创建 = **空** → 每次成功加载 Skill/Tool 把其 `capability_axes` 并入(单调增长) → **任务结束清空**。跨任务复用会泄漏上一任务能力(安全问题),禁止。

### D.3 索引与现实对账(正确性,非性能)

`discover()` 返回**全量快照**。`on connect / refresh / server 启停`:`snapshot = discover()` → `index.delete(消失的)` → `index.upsert(新增/变更)`。两道防线:对账删大部分 stale;漏网者由 C.4 的 `is_live()` 在 call 前再剔 → 绝不把已消失工具喂给模型烧预算。

### D.4 `resolve()` 丢弃事件 → trace(安全事件,非普通 log)

"一个 Skill 声明的工具有一半没解析到" = 安全相关(Skill 名过期 / 有人塞 catalog 不认的名字试探)。**每个被丢弃的名字 append 一个 trace 节点**(同 ledger 扣减形态),归入"控制历史全可审计"链路,SP2 审计链可见。全部解析不到 → 该 Skill 工具集为空 → 当**旁路(ceiling=Low)**处理,不报错卡死。

### D.5 embedding 本地起 → 常驻

独立 `llama-server --embedding` 起一个**小模型**(如 bge-m3,轻、中英混合,适合学件描述),**随 app 常驻**(注册批量 embed + 每次查询都要它,按需起会每任务冷启延迟)。

> **SP1 与主模型无关**:它只要求模型能产出 `IntentSignal`,不关心主模型是谁(可插拔)。embedding 模型与主模型的 VRAM 预算是部署期配置,不属本 spec —— 写死具体型号/显存只会让 spec 在换模型后显得过期。

### D.6 `core` 定义 + 存储位

`core` = **一组永远可用、无需检索、低风险的基础工具**,由 `CapabilityCatalog` 的 `is_core: bool` 标记(固定白名单,内核所有)。**必含 `search_tools` 元工具**(否则降级时模型连"请求检索"都做不到)。core 集保持**极小且低危**。降级路径(D.7)的目标即 `core ∪ loaded`。

### D.7 错误处理(失败一律闭合,不抛异常)

| 情形 | 处理 |
|---|---|
| 检索召回 stale 工具 | `is_live()` call 前剔;漏网→执行错→`retry_budget` 兜底 |
| embedding server down | 检索失败闭合 → 降级到 `core ∪ loaded` + 告警,不崩 |
| `requested_tools` 全解析不到 | 当旁路(ceiling=Low),不卡死 |
| 任一 budget 归零 | 强制终止节点,产出 **Kernel 的"预算耗尽"结局(非模型自述)** |

### D.8 Native/MCP adapter 落地

| adapter | discover() | 执行 | 命名空间 |
|---|---|---|---|
| `McpToolAdapter` | 包 `StdioMcpTransport`,`list_tools`→`DiscoveredTool` | 现有 `McpExecutor` | `mcp:<id>/<tool>` |
| `NativeToolAdapter` | 把手写在 `build_chat_registry` 的 ToolSpec 移进来 | 现有 fs/shell/search executor | `native/<tool>` |

能力一律 discover 之后由 `CapabilityCatalog` 赋,adapter 不碰。

---

## E. 测试策略

**单元(happy path):**
- `effective_tools` 六项交集**逐个验收窄**:catalog / `delegation(None→ALL)` / ceiling / availability / `resolve(requested)` / candidates;bypass(via_skill=false)时高危工具被剔。
- 两段闸门:`empty→trivial` / `⊄→检索` / `else→规划`;`loaded_axes` 任务边界重置。
- ledger 扣减 → trace 节点;归零 → 强制终止。
- 索引 diff:消失工具被删且不再被召回;`resolve` 逻辑名→全名、未解析丢弃 + 出 trace。
- `via_skill` per-step:先 Skill(High)后旁路步回落 Low,即便 `loaded_axes` 含 Write。

**集成(失败闭合 —— 鲁棒性主张的唯一验证):**
- **embedding server down:** 断言任务不崩、降级到 `core ∪ loaded`、产出告警。
- **budget 归零:** 断言产出的是 **Kernel "预算耗尽"终止节点**,而非模型自述结束。
  > 守的是"终止权在 Kernel 不在模型"红线。没有这条测试,这条红线在运行时无人看守(模型可学会自说"我做完了"伪装终止)。
- 用 `ScriptedModel` + 假 adapter 跑整环,断言转移全确定。

---

## F. 安全不变量(本 spec 必须保持)

1. **能力/风险/授权 Kernel 所有**:adapter/server/Skill 是描述层,只请求不授予(C.4 交集形式化)。
2. **粗轴是模型能看到的唯一能力词表**:不泄露具体 risk/tool(C.1)。
3. **bypass ceiling=Low 常量**:无 Skill 背书碰不到高危(C.4 / D.1)。
4. **控制权在 Kernel**:是否检索/重试/重检索/终止全确定性,模型决策面仅 4 个内容项(B.2/B.3)。
5. **终止权在 Kernel**:结束由 audit 派生证据或预算归零,非模型自述(B.3 + E 集成测试)。
6. **全可审计**:ledger 扣减、resolve 丢弃、**终止原因**(`Completed/BudgetExhausted/StepExhausted`)都进 trace(B.1/B.3/D.4)。终止原因必须可见,E 测试才能断言"是 kernel 预算耗尽节点而非模型自述"。

---

## G. 范围外(后续 spec)

- **SDK/OpenAI/gRPC adapter**:trait 已预留,YAGNI,不实现。
- **SP2**:`DelegationGrant` 强制接入 dispatch 入口(本 spec 已为其留好 `delegation_envelope` 交集位)、append-only 防篡改审计链(本 spec 的 trace 节点是其原料)、参数 path-traversal 过滤。
- **SP3**:`HttpMcpTransport` 127.0.0.1 绑定 + 请求签名。
