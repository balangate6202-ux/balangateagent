# 对话驱动的 Agent 工作流画布（Agent Workflow Canvas）设计

## 定位与一句话

不是再造 ComfyUI / n8n，而是给现有安全内核长出一张**对话驱动、可视化、单节点可确认**的脸:
**agent 把任务分解成节点图（提议），人在节点边界确认,每个 effectful 节点过同一条安全内核裁决,危险节点必停、安全节点自动流——agent 的自由度被锁在"选择与连接节点"之内,整链条不跑偏。**

ComfyUI/n8n 给不了这个:它们的架构里 agent 不是一等公民,也没有"每个动作过 L0–L3 策略门"的底座。本项目把那个已建好的底座可视化兑现。

## 关系与前置(几乎全是复用)

本 spec 是「工作流画布」子项目,是整套桌面应用愿景的旗舰视图。它**完全复用底层安全内核,不新建独立权限逻辑**。前置均已实现并测试(181 测试全绿):

| 复用的内核能力 | 在画布里的角色 |
| --- | --- |
| `agent-core::evaluate_invocation`(L0–L3 策略门) | 每个 effectful 节点执行前的门控;节点 risk 的客观来源 |
| `ConnectorCapability` | 决定节点 risk(只读/本地写/外发) |
| `autonomy::TaskPlan`(验证 DAG)+ `StepStatus` | 画布的**数据模型**与节点状态 |
| `autonomy::run_checkpointed`(检查点/跳过已完成/不重放) | 逐节点推进引擎 |
| `agent::CompletionEvidence` / evidence-gated 完成 | 节点"完成"凭证(审计派生,非模型嘴说) |
| `delegation`(grant 收窄 + 级联 + live-status 单元) | 子 agent 节点 |
| `mcp` / `n8n_executor` / `skill` / `WorkspaceExecutor` / `ShellExecutor` / `search` | 各类型节点的执行后端 |
| `injection_guard`(结果框定不可信) | 节点输出回灌模型前的处理 |
| IPC `ServerEvent` 契约 + Tauri event | 节点状态实时回推 |
| `routing::EgressCard` | 云端首次外发的审批(与节点审批卡统一,见安全不变量) |

新增的只有:**画布层薄适配**(节点注册表 ← ToolSpec、状态灯 ← 事件流)、**控制节点**(纯编排、无副作用)、**WorkflowGraph 序列化层**。

## 目标

打通一条可用主链路:**人给目标 → agent 对话分解为节点图 → L0–L3 分级确认 → 逐节点执行 → 实时状态可见**。让"可控的 agent 工作流"成为可用产品,同时把 agent 的不可控性约束在节点边界与审批卡之内。

## 非目标(各自后续独立 spec)

- **协作视图**(私聊/群聊/工作圈 IM + 委派树可视化):后端已就绪,UI 是另一个大子项目 → v1 仅导航占位入口。
- **技能管理 / MCP 管理**的完整增删改后台:v1 中技能/MCP 仅作为"画布上的构件/节点"被使用,不做管理界面 → 导航占位。
- **学件式语义检索 / 构件市场**(按规约自动匹配、推荐、复用构件):v1 仅做构件规约 + 注册表 + 静态组合(人/agent 从已注册构件里选);语义可匹配规约与"构件市场"另立 spec。
- **图作为规格(graph-as-spec)/ 确定性数据流引擎(typed edges 传数据)**:不进首版(见执行模型)。
- 企业级多租户 / SSO / 集中审计。

## 执行模型:图作为轨迹(graph-as-trace)

v1 采用 **graph-as-trace**:agent 用对话/`TaskPlan` 驱动,画布**可视化 + 门控**,连线表**因果/顺序**(不按边传数据)。这是复用最多、几乎零新后端的路径。

为未来的混合模式(B:"把满意的一段钉成可复跑子图")**留三个口子**(见后)。**图作为规格(C)**不进首版——它需要新建确定性数据流执行器,是另一个项目量级。

## 范围(v1)

**纳入:**
1. **应用壳**:左侧图标导航(对话/工作流/协作/技能/MCP/设置)+ 中英文(中文默认)+ 设置(模型/API 选择,本地/云)。
2. **工作流画布(核心)**:LiteGraph 画布 + 对话停靠区,主链路如上。
3. **对话视图**:轻量单 agent 聊天(IM 气泡,流式),给不需建图的快速任务。
4. **构件层(打地基)**:构件规约 schema(自描述:capability→risk / 类型化端口 / 参数 / 适用描述)+ 构件注册表(汇集 ToolSpec/skill/MCP)+ **节点 = 一个或多个构件组合**。
5. **节点类型(首版)**:fs / shell / web / 技能 / MCP / n8n / 子agent(全复用)+ 控制节点(分支/循环/合并,唯一全新)。
6. **视图合一**:工作流视图 = 对话停靠区 + 画布(对话驱动,保留手动设置);轻量「对话」入口独立保留给不建图的快速问答。
7. **B 的三个口子**:H1 序列化(做)/ H2 可加载(留接口)/ H3 复跑必重过门(设计即保证 + 测试)。

**不纳入:** 协作 IM / 技能·MCP 管理后台 / 学件式语义检索·构件市场 / 确定性数据流引擎(见非目标)。

## 分层架构

```
① 可信输入:人在 chat(唯一可信指令源) + Agent=规划器(提议节点/连线,无执行权)
        ▼ 提议(对话驱动编排)
② 画布层:LiteGraph(渲染,vendored)+ Preact/htm(对话/参数/控制周边,vendored)
        ▼ 推进一个节点 = agent 提议一次工具调用
③ 编排/执行层(复用 autonomy):TaskPlan(DAG) · run_checkpointed · StepStatus · evidence-gated 完成
        ▼ 每节点执行前过门
④ 安全内核(复用 agent-core):evaluate_invocation → L1 自动 / L2 预览确认 / L3 审批卡
        injection_guard · 审计 · delegation(子 agent 节点)
        ▲ 状态/审计/token   ▼ 实时回推
⑤ Tauri event:StepStatus / tool_status / token / 审批请求 → 画布节点灯实时刷新
```

UI 与画布层**无任何执行权**;一切落到 ③→④,与单 agent 路径同一信任边界。

## 节点模型(node = 安全内核能力单元)

**节点 = 一个或多个构件(Component)组合。** 构件才是原子的、可复用、自描述的能力单元;单构件 = 最简节点,`skill`(打包工具子集)本质已是"多构件组合的节点"。

```
Component {                  // 构件:原子能力单元 = 描述层 + 安全层(两层分离)
  id, kind,                  // tool | skill | mcp | n8n | subagent

  // ── 描述层(自描述规约;作者/模型可提供;仅功能语义,绝不含安全属性)──
  self_desc {
    applicability,           // 学件:能做什么 / 何时适用 / 可否复用(供检索复用)
    ports{in[], out[]},      // ComfyUI:类型化端口"声明形式"(v1 仅借形式;按类型传数据→B/C)
    params_schema,           // Delphi:published 属性式可视化类型化配置(v1 用)
  }

  // ── 安全层(内核拥有;绑定 + 裁决;不进自描述,作者/模型不可声明)──
  capability_ref,            // 内核把构件绑定到已注册原语(ToolSpec/skill/mcp/...)
  risk,                      // = evaluate_invocation 算出;不可声明
}

Node {
  id, title,
  components: [Component],  // 一个或多个构件
  risk,                     // = max(components.risk);仍由内核算、不可声明
  params,                   // 各构件参数实例(匹配其 params_schema)
  state,                    // 见下方状态机
  evidence,                 // Done 时的 executed_actions(审计派生)
}
```

**核心不变量:`risk` 由内核计算,任何人不可声明。** 若 risk 能被 agent 或构件作者标注,"不跑偏"即破——出错/恶意的 agent 可把一个 L3 外发构件标成 L0 自动流。risk = `evaluate_invocation` 对该 capability 的客观裁决,是节点级不跑偏的根;节点 risk 取其构件的最高级。

### 分层吸收三范式(每条只进描述层,绝不进安全层)

| 范式 | 借来做什么 | v1 边界 |
| --- | --- | --- |
| **Delphi 构件** | 节点**参数/属性面**:published 属性式的可视化、类型化配置 | **v1 用** |
| **ComfyUI 构件** | 节点**端口/类型声明**:INPUT/RETURN 类型声明的**形式** | v1 借形式;"按类型传数据"的执行语义留 **B/C**(graph-as-trace 不按边传数据) |
| **周志华「学件」** | 节点/**子图**的**自描述规约**:描述"能做什么、可否复用"——"自描述节点封装给别人用"的理论基础 | v1 写全功能规约;**学件式语义检索/构件市场**另立 spec。**规约只描述功能语义,绝不描述安全属性** |

映射现有内核:构件 ≈ 增强版 `ToolSpec`(描述层加 `applicability` + 端口形式);`skill` ≈ 多构件组合节点;**构件注册表** v1 由 `ToolSpec` / `skill` / `mcp` 目录汇集。**子图也可带自描述规约**打包复用(接 H1 序列化 / H2 加载),这正是"自描述节点封装给别人用"的落点。

### 构件 / 节点类型 ↔ 内核原语(全复用,除控制节点)

| 类型 | 内核原语 | 风险/门控 |
| --- | --- | --- |
| fs / shell / web 构件 | `ToolSpec` + `ConnectorCapability` | 由 capability 算 risk,过策略门 |
| 技能(= 多构件节点) | `skill` manifest(校验和 + 工具子集授权) | 子集内各构件各自过门 |
| MCP 构件 | `mcp` 本地能力目录 + stdio/HTTP 传输 | 能力来自本地目录,过门;参数过 egress 扫描 |
| n8n 工作流构件 | `n8n_executor` | 外发 → L3 审批 |
| 子 agent 构件 | `delegation` grant(收窄 + 级联 + live-status) | 签发本身过策略评估;近 L3 需人工确认 |
| **控制(分支/循环/合并)** | **新增**:节点级构造(非构件),纯编排、无 capability、无副作用 | **不过门**(无副作用),但循环必须有上界 |

### 节点状态机(与后端 `StepStatus`/`TaskState` 完整对齐)

```
Pending ──▶ Running ──▶ Done
   │           │     └─▶ Failed        (执行出错 / 无证据)
   │           ├──────▶ AwaitingApproval ──(批准)─▶ Running
   │           │                         └─(拒绝)─▶ Skipped
   │           └──────▶ Waiting ─────────────────▶ Running   (等外部:子agent/n8n 在途)
   └────────────────────────────────────────────▶ Skipped    (上游分支未选中 / 被拒)
```

- **Skipped**(补丁①):被拒后跳过或分支未选中,**区别于 Failed**(后者是真出错)。映射后端 `StepStatus::Skipped`。
- **Waiting**(补丁①):等外部返回(子 agent / n8n 在途),映射后端等待语义。补这两态,画布灯才不会在"后端 Waiting/Skipped 但节点不知显示啥"处出现状态缺口。
- 其余:`Pending/Running/Done/Failed` 直接对 `StepStatus`;`AwaitingApproval` 对策略门 `RequireApproval`。

### 控制节点的门控不变量(补丁③,最该写死)

控制节点无副作用、不过门,但**它改变的只是执行拓扑(分支走哪条、循环转几次),绝不改变其内部 effectful 节点各自必须过门的事实**。具体:

> **循环体 / 分支体内的 L2/L3 节点,每次迭代 / 每次进入都重新过 `evaluate_invocation`、重新弹审批卡——不得因"在循环体内、第一圈批过了"就后续自动流。**

否则循环会变成审批旁路(批一次、循环跑一千次)。这与 H3(复跑必重门控)、与"审批 per-action 不被结构偷渡"是同一精神,只是发生在循环结构。循环另需**迭代上界**(复用 autonomy 的 attempt 上界哲学),防无界失控。

## 主链路:对话 → 节点 → 门控 → 实时状态

1. 人在对话停靠区输入目标(**可信指令源**)。
2. agent = 规划器,产出 `TaskPlan` → 渲染为节点/连线(**只是提议,零执行**)。
3. 人可编辑:增删/重排节点、改参、钉住(**人的编辑可信**,可直接改图);agent **只能提议**。
4. 运行:`run_checkpointed` 逐节点推进。每个 effectful 节点 = agent 的一次工具调用提议 → `evaluate_invocation`:
   - **L0/L1**(只读/可逆)→ 自动流,灯:运行中 ▸ 完成。
   - **L2**(本地写)→ 预览 + 审批卡;**L3**(外发/删除/提权)→ 审批卡。人点批准才执行。
   - 批准 → 执行 → 记 evidence → Done;拒绝 → Skipped,反馈给 agent。
   - **子 agent 节点** → 签发收窄 grant,子在 live-status 单元下跑;级联/撤销实时反映到该节点(节点进 Waiting/Skipped)。
5. 状态/token 经 **Tauri event** 回推 → 节点灯实时刷新(组态王式)。
6. **不跑偏的强制保证**:agent 只能提议节点;每个 effectful 节点必过门;L2/L3 必停人确认。agent 自由度被锁在"选择 + 连接节点",危险节点恒停。

## 安全不变量(spec 级,实现必须满足)

1. **描述层 / 安全层分离(吸收三范式的唯一红线)**:节点/构件的**自描述规约**(学件 `applicability` + ComfyUI 端口形式 + Delphi 参数面)仅含**功能语义**,作者/模型可提供、可丰富;而 **`risk`、门控、`capability_ref` 由内核拥有与裁决——绝不进入自描述,作者/模型不可声明**。描述层可任意丰富,**安全层不可被描述层侵入**。(否则:一个 L3 外发构件可在自描述里把自己标成 L0 自动流,"不跑偏"即破。)
2. **人编辑可信 / agent 提议不可信**:agent 不能直接执行,只能提议节点;人可直接改图。
3. **统一审批卡(补丁②)**:节点 L2/L3 审批卡 与 设置里的云端 `EgressCard`,**是同一个审批卡组件渲染不同动作**,而非两套 UI。保证用户确认心智一致,避免两套审批逻辑演化出不一致的安全行为。
4. **循环不旁路门控(补丁③)**:循环/分支体内 effectful 节点每次迭代重新门控(见上)。
5. **复跑不旁路门控(H3)**:见 B 口子。
6. **模型输出是不可信数据**:所有模型/工具文本转义渲染(textContent / 框架默认转义,**绝不 innerHTML**);与后端 `injection_guard` 一脉相承,守住 XSS。
7. **agent 协作消息永久不可信**(后续协作视图):`UntrustedMessage`,不能触发工具;只有人在 chat 的指令可信。

## B 的三个口子(v1 设计进去,几乎零成本)

未来的混合模式 B 是"把满意的一段钉成可复跑子图"。v1 不实现 B 的完整体验,但**现在就设计好三个口子**,使 B 落地时无需触碰安全路径:

- **H1 序列化(v1 做)**:`WorkflowGraph { nodes[type, capability_ref, params, position], edges }` → JSON,可存盘。`TaskPlan` 本就 serde,加画布坐标/`capability_ref` 即可。
- **H2 可加载(v1 留接口)**:载入 `WorkflowGraph` → 还原画布 + 重建 `TaskPlan`。完整加载 UI 归 B;v1 保证数据模型与重建路径存在,不被其它设计堵死。
- **H3 复跑必重过门(安全不变量,设计即保证)**:载入图复跑 = **新会话**,每节点重走 `evaluate_invocation`,L2/L3 重弹审批;**绝不缓存上次审批**。会话内 `executed_call_ids` 防重放仍只管"同一次运行别重复执行副作用"。

  H3 不是"新增一道防旁路机制",而是"**不引入审批缓存**"这个克制本身就保证了它——没有缓存就没有可被攻破的缓存。安全靠"不做某件事"保证,比"多做一道防护"更可靠。**测试钉死**:载入含 L3 节点的图,复跑必弹审批卡。

## 技术与边界

- **栈**:LiteGraph.js(画布渲染,本地 vendored,不走 CDN)+ Preact/htm(对话/参数/控制周边,本地 vendored)+ Tauri 命令&事件 + Rust 内核(执行/策略/审批/状态/审计)。**零 npm 构建步骤、离线、供应链极小。**
- **为什么 vendored 而非 npm/Vite**:符合项目离线、供应链可控、单信任边界的定位;Preact/htm 文本插值默认转义,守住"不拿模型字符串当 HTML"的安全线。
- **画布交给 LiteGraph,不自造**:差异化在"agent 编排 + 节点确认 + 安全管控",不在"怎么画一个能拖拽连线的画布"。LiteGraph 原生支持动态节点注册、连线、子图封装、节点内画实时状态。
- **安全边界**:UI 无执行权;节点 risk 由内核算;模型/工具文本一律转义渲染;协作消息(后续)永久 untrusted。

## 测试

- **Rust(主战场)**:
  - 节点 → capability 映射走现有 `evaluate_invocation` 门测试。
  - **新增**:控制节点迭代有界(无界循环被拒);**H3 复跑重门控**(载入含 L3 节点的图,复跑断言必 `RequireApproval`);**补丁③ 循环重门控**(循环体内 L3 节点每圈断言重新 `RequireApproval`,不被首圈审批偷渡)。
  - `WorkflowGraph` 序列化 round-trip(H1);**构件规约 schema round-trip + 节点=多构件组合**(node.risk = 各构件最高级)。
  - **红线**:构件自描述里即便声称 `risk=L0`/伪造能力,执行仍以内核 `evaluate_invocation` 算出的 risk 为准、该审批照样审批(自描述不能覆盖安全层)。
- **前端**:textContent/默认转义不变量(模型字符串不进 innerHTML);从 `ServerEvent` 渲染节点状态。headless 环境难做 e2e,以 Rust 契约测试 + 手验为主。

任一安全测试不过(risk 可被声明 / 控制节点无界 / 循环或复跑旁路门控 / 模型字符串进 innerHTML),不进入下一步;所有模糊判定 fail-closed。

## 未决问题(实现前定清)

- **WorkflowGraph / 构件注册表 与 TaskPlan 的边界**:画布坐标 + 构件组合 + 构件规约放进 `TaskPlan`(扩展现有结构)还是独立的画布/构件层(引用 `TaskPlan` 的 step id)?倾向后者(画布层 + 构件注册表独立,不污染 autonomy 的纯逻辑),实现前定。
- **构件规约的 `applicability` 字段形态**:v1 用自由文本 + 关键字(供人/模型读),还是预留结构化槽位(为将来学件式语义检索铺路)?倾向"自由文本 + 关键字",但字段位置预留,实现前定。

(已定)**视图合一**:工作流视图 = 对话停靠 + 画布(对话驱动,保留手动设置);轻量「对话」入口独立保留。

## 第一里程碑

可在工作流视图里:输入一个目标 → agent 产出 `TaskPlan` 并渲染成节点图 → 点运行 → L0/L1 节点自动流并实时亮灯、L2/L3 节点弹**统一审批卡**等人确认 → 完成节点显示 evidence。并使下列安全断言全部成立(Rust 测试):risk 不可被节点声明、无界循环被拒、循环体内 L3 节点每圈重新审批、载入含 L3 节点的图复跑必重新审批。协作/技能/MCP 管理界面为导航占位。
