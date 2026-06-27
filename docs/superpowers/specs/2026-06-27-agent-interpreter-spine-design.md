# AgentInterpreter 脊柱(SP-A)设计

**状态:** 设计评审中
**日期:** 2026-06-27
**分解:** 本 spec 是 AgentInterpreter 运行时的 **SP-A(脊柱)**。SP-B(IntentParser:NL→TaskSpec)、SP-C(CapabilityResolver+ParameterBinder)、SP-D(ResultNormalizer)各自立 spec,插进脊柱的"步骤前/步骤内/步骤后"。

**目标(一句话):** 把 Skill 从"高级 Prompt"升级为**可编译、可执行、可审计、可重放的程序**——Skill 编译成类型化 ExecGraph(DAG),由解释器按节点类型确定性执行,LLM 只在语义节点填内容、不能改图的结构与权限。

**架构(2-3 句):** 两层——`interpreter-protocol`(纯契约:节点类型、ExecGraph、5 个 trait)与 `interpreter-runtime`(实现:复用 `autonomy.TaskPlan` 的依赖/执行/checkpoint/恢复 + 类型化 NodeExecutor + SkillCompiler)。控制流是一等数据对象(ExecGraph),既是计划也是 trace 骨架(graph-as-trace)。**执行并行、决策串行**,seq 按拓扑序分配 → 可重放。

**Tech Stack:** Rust(`agent-runtime`),复用 `agent-core` 门控、`autonomy` 运行时、`DelegationGrant`、`ApprovalCard`、SP1 的 `CapabilityCatalog`/`effective_tools`/工具索引。

---

## §0 范围

**SP-A 内**:`interpreter-protocol` 层(类型 + 5 trait)+ `interpreter-runtime` 层(SkillCompiler、类型化 NodeExecutor 四类分派、Evaluator、RecoveryManager、Interpreter 主循环、并发/确定性)+ Skill 加 `steps`。

**不在 SP-A**:SP-B IntentParser、SP-C CapabilityResolver/ParameterBinder 的完整实现(脊柱只调用其 trait,minimal 实现先占位)、SP-D ResultNormalizer 完整实现、画布 UI(只保证 ExecGraph↔WorkflowGraph 可投影)。

**红线(贯穿)**:节点类型编译期固定、运行时 LLM 不可改;`ExecNode.capability` 是**请求非授权**(授权在分派时裁决);重放可信。

---

## §1 两层结构与主循环

**Layer 1 `interpreter-protocol`(纯契约,无模型/无具体底座)** —— 节点类型、ExecGraph、`NodeOutcome`/`Verdict`/`RecoveryAction`/`Termination`、5 个 trait(`SkillCompiler`/`NodeExecutor`/`Evaluator`/`RecoveryManager`/`Interpreter`)。三条边界(NL↔结构化、抽象能力↔具体工具、概率↔确定性)的载体。

**Layer 2 `interpreter-runtime`(实现,最大化复用)** —— 运行时 = `autonomy.TaskPlan`(依赖/执行/证据/失败/checkpoint 已有);类型化 `NodeExecutor` 按 kind 分派(确定性→工具、语义→schema-LLM、子Agent→DelegationGrant);`SkillCompiler` 把 Skill.steps→ExecGraph;`WorkflowGraph` 作画布视图(编译期 ExecGraph 双向可投影,运行时 replan 子图单向投影、标"运行时生成")。

**主循环:**
```
TaskSpec → SkillCompiler.compile(Skill) → ExecGraph → validate()
loop:
  取 runnable 节点(deps 满足 ∧ 非 Suspended,受 max_concurrent)→ 【并行】execute
  回到【串行点】按拓扑序处理每个完成:evaluate(分类) → 
    Pass        → 置 Done,输出可用
    NeedsRecovery(class) → RecoveryManager 取动作(扣对应预算)
    Block       → 下游 Blocked(审批否决)
    Terminate   → 收束
  Suspended(等审批)节点不阻塞调度,人类响应按 token 唤醒
  全 Done ∨ 任一预算归零 ∨ 不可恢复 → 终止
每个决策在串行点 append 一个 Decision trace 事件(seq 按拓扑序)。
```

---

## §2 数据模型与协议 trait(权威定义,后文只引用不重复)

```rust
// ---- 节点 ----
/// 编译期由 SkillCompiler 固定;LLM 只填内容,运行时永不可改 kind。
pub enum NodeKind { Deterministic, Semantic, SubAgent }

/// 节点上的人工审批【前置门】(不是 NodeKind)。否决 = 控制流事件(下游 Block),非数据。
pub struct ApprovalPolicy { pub reason: String, pub min_risk: RiskLevel }

pub struct ExecNode {
    pub id: String,
    pub kind: NodeKind,
    /// 【请求】的粗能力轴 — NOT a grant。授权在 NodeExecutor 分派时经 resolve→门控→六项交集裁决,
    /// 绝不在编译期(第三方 Skill 作者无法自我授权)。
    pub capability: Vec<CapabilityAxis>,
    /// 抽象能力 id(如 "financials.point_in_time"),分派时由 CapabilityResolver 绑到具体工具。
    pub capability_ref: Option<String>,
    /// 仅 Semantic:那一次 LLM 输出必须满足的 JSON schema。
    pub output_schema: Option<serde_json::Value>,
    /// 高危节点的前置审批门;None = 无需审批。
    pub requires_approval: Option<ApprovalPolicy>,
    /// 数据依赖(上游输出→本节点入参),同时定义 DAG 边。
    pub inputs: Vec<InputBinding>,
}
pub struct InputBinding { pub from_node: String, pub path: String, pub as_param: String }

pub struct ExecGraph { pub nodes: Vec<ExecNode> }
impl ExecGraph {
    /// 编译期 + replan 子图接入前都必须调:无环、无悬空依赖(from_node 存在)、
    /// 审批门覆盖的高危节点其 capability 确实达 min_risk。不合法的图进不了 interpreter。
    pub fn validate(&self) -> Result<(), GraphError>;
}
pub enum NodeState { Pending, Running, Suspended, Done, Failed, Blocked }

// ---- 结果与判定 ----
pub enum ErrorClass { Transient, Permanent }
pub enum NodeOutcome {
    Success(serde_json::Value),
    SchemaViolation { detail: String },   // 语义节点契约违约(第五类失败)
    ToolError(ErrorClass),
    CapabilityMissing,
    Denied,                               // 审批否决 → 下游 Block
    AwaitingApproval { token: String },   // 审批挂起(非阻塞;节点置 Suspended)
}
/// Evaluator 只【分类】,无预算副作用。
pub enum FailureClass { SchemaViolation(String), ToolError(ErrorClass), CapabilityMissing, GraphInvalid }
pub enum Verdict { Pass(StepEvidence), NeedsRecovery(FailureClass), Block, Terminate(Termination) }
/// RecoveryManager 定动作 + 扣预算(唯一预算所有者)。
pub enum RecoveryAction {
    RetrySameNode { delay: Duration },  // 瞬时错退避;Semantic schema 错 delay=0 + 回灌 last_error
    ResolveAlternative,                 // 已召回集换实现(免费)
    Reretrieve,                         // 回检索器召回新候选(扣 retrieval)
    ReplanSubgraph { from: String },    // 扣 replan;barrier 排空在飞;新子图 validate() 后接入
    Terminate(Termination),
}
pub enum Termination { Completed, BudgetExhausted(&'static str), StepExhausted, ApprovalDenied, Unrecoverable(String) }

// ---- 预算(唯一权威定义)----
pub struct BudgetLedger { pub step: u32, pub retrieval: u32, pub retry: u32, pub replan: u32 }
impl BudgetLedger {
    /// 子 Agent 预算从父【剩余】切出且每项 ≤ 父剩余(单调收窄防逃逸);父立即扣减。
    pub fn carve(&mut self, child: BudgetLedger) -> Result<BudgetLedger, Termination>;
    /// 子 Agent 终止时未用余额 merge 回父(借出+归还=预算守恒,不虚耗)。
    pub fn settle(&mut self, child_remaining: BudgetLedger);
}

// ---- 节点执行上下文 ----
pub struct NodeCtx {
    pub inputs: serde_json::Value,        // 由 InputBinding 从上游输出绑定
    pub last_error: Option<String>,       // schema 重试时回灌给 LLM 的纠错反馈
}

// ---- 5 个协议 trait(protocol 层只签名,实现在 runtime)----
pub trait SkillCompiler { fn compile(&self, skill: &SkillManifest, task: &TaskSpec) -> Result<ExecGraph, CompileError>; }
pub trait NodeExecutor  { async fn execute(&self, node: &ExecNode, ctx: &NodeCtx) -> NodeOutcome; }
pub trait Evaluator     { fn evaluate(&self, node: &ExecNode, outcome: &NodeOutcome) -> Verdict; }
pub trait RecoveryManager { fn recover(&self, class: &FailureClass, ledger: &mut BudgetLedger) -> RecoveryAction; }
pub trait Interpreter   { async fn run(&mut self, graph: ExecGraph) -> InterpreterOutcome; }
```

**Skill 加 steps**:`SkillManifest += steps: Vec<SkillStep>`,`SkillStep{id, kind, capability_ref, capability, output_schema?, requires_approval?, inputs}`。SkillCompiler 据此定 NodeKind(运行时不可改)。`steps` 进 `compute_checksum`(完整性)。

---

## §3 执行语义:分派 + 恢复转移表

**审批前置门(任何 kind 之前)**:节点带 `requires_approval` 且其裁决 risk ≥ `min_risk` → `NodeExecutor` 立即返回 `AwaitingApproval{token}`(**不阻塞**),节点置 `Suspended`;interpreter 继续调度其它 runnable 节点。人类经 `ApprovalCard` 响应后按 token 唤醒:批准→重走执行;否决→`Denied`→下游 `Block`。**(解决 SP1 遗留的"审批异步 vs 主循环同步"——DAG 并行不被审批冻住。)**

**NodeExecutor 按 kind 分派:**
- **Deterministic**:`CapabilityResolver.resolve(capability_ref)`→具体工具 → `ParameterBinder` 绑 `inputs` → `PolicyEnforcer`(`evaluate_invocation` + `effective_tools` 六项交集,`capability`=请求在此裁决)→ 运行工具 → `ResultNormalizer` → `Success`/`ToolError`/`CapabilityMissing`。
- **Semantic**:组 prompt(若重试,注入 `ctx.last_error`)→ **恰好一次** schema 约束 LLM → 校验 `output_schema` → `Success` 或 `SchemaViolation{detail}`。
- **SubAgent**:`父.carve(子预算)` → 以 `DelegationGrant`(预算/权限/TTL 收窄)跑受限子 Agent → 终止时 `父.settle(子剩余)` → `Success`/`Terminate`。

**Evaluator(分类)→ RecoveryManager(动作+预算)转移表:**
| FailureClass | 动作链(RecoveryManager) |
|---|---|
| `SchemaViolation(detail)` | `RetrySameNode{delay:0}` + 回灌 `last_error=detail` ×`retry` → Terminate |
| `ToolError(Transient)` | **仅当回执 `EffectState=None` 才** `RetrySameNode{delay:指数退避}` ×`retry`;`Committed`→禁重试(继续/补偿);`Unknown`→禁自动重试(查状态/审批/终止)。见 §5。 |
| `ToolError(Permanent)` | `ResolveAlternative`(免费)→ 无果 `Reretrieve`(扣 `retrieval`)→ Terminate |
| `CapabilityMissing` | `ResolveAlternative` → `Reretrieve`(扣 `retrieval`)→ `Terminate(Unrecoverable("capability"))` |
| `GraphInvalid` | `ReplanSubgraph{from}`(扣 `replan`,barrier+validate)→ Terminate |

终止原因(`Termination`)与每次预算扣减都进 Decision trace(§4)。

---

## §4 并发与确定性(可重放性根基)

**总纲:执行并行,决策串行。** `NodeExecutor::execute()` 可并行(纯执行、无共享可变状态);**evaluate → recover → 扣预算 → 改图状态 → append Decision** 全在主循环**单一串行点**。预算账本永不并发扣减。

**① seq 按拓扑序分配(可重放最后一道缝,写死):** 多个并行节点完成回到串行点的**到达顺序是非确定的**(LLM/子进程抖动)。因此 `Decision.seq` 的分配**依据节点的 DAG 拓扑序(并列以 node id 字典序断)、与到达时序无关**。**记录**模式按拓扑序分配 seq;**重放**模式按 trace 里的 seq **单线程**重跑、不并行。→ 同一 trace 重跑结果一致。

**② replan = barrier,只等 Running 不等 Suspended:** `ReplanSubgraph` 时停止调度新节点,**让 Running 节点跑完(到 Done/Failed,绝不强杀)**;**Suspended(等审批)节点视为已落地的非活动态,barrier 不等它们**——在新子图内则随替换作废(token 失效),在子图外则保持挂起。(不写清则 replan 被待审批节点冻住,重新引入审批冻图。)排空后:新子图 `validate()` → 合法才接入,不合法当 replan 失败(扣 `replan`/Terminate)。

**③ trace 两类事件:**
```rust
pub enum TraceEvent {
    Decision { seq: u64, kind: DecisionKind },        // 串行、按拓扑序定序、参与重放
    Execution { node: String, at: DateTime<Utc>, ev: ExecEvent }, // 并行、墙钟时间戳、仅记录不参与重放
}
```
墙钟用**可序列化** `DateTime<Utc>`(不用 `Instant`——单调时钟不可序列化、跨重启无意义;trace 要持久化 + 喂 SP2 审计链)。**重放只依赖 Decision 的 seq 顺序**。

**④ 并发上限(正确性,非性能):** `ConcurrencyLimits{ semantic, deterministic, subagent }`。单 llama-server → `semantic` 默认 **1-2**;`deterministic` ≈ 核数;`subagent` 低(1-2)。runnable 超限排队。

**⑤ SubAgent 预算守恒:** `carve`(借出,每项 ≤ 父剩余,单调收窄防递归逃逸)+ `settle`(子终止归还未用余额)= 借出+归还,父预算不虚耗。

---

## §5 与现有件的接合(全复用,不重造)

| 协议组件 | 复用 |
|---|---|
| ExecutionRuntime(依赖/执行/证据/失败/checkpoint) | `autonomy.TaskPlan` + `StepRunner`(类型化 NodeExecutor 即新的 StepRunner 实现) |
| PolicyEnforcer | `agent_core::evaluate_invocation` + SP1 `effective_tools` 六项交集(`capability` 请求在分派裁决) |
| SubAgent | `DelegationGrant`(delegation pack)+ `BudgetLedger.carve/settle` |
| Approval | 现有 `ApprovalCard` + approve/deny 命令(token 唤醒 Suspended 节点) |
| CapabilityResolver(`capability_ref`→具体工具) | SP1 `CapabilityCatalog.resolve` + 工具索引(SP-C 完整实现;脊柱先 minimal:catalog 直查) |
| ExecGraph 画布视图 | `workflow.WorkflowGraph`(编译期双向投影;replan 子图单向、标"运行时生成") |
| trace | Decision/Execution 事件落盘,作为 SP2 审计链原料 |

SP-B/SP-C/SP-D 未完成期间:IntentParser 先用直通(message 当 TaskSpec)、CapabilityResolver 先 catalog 直查、ResultNormalizer 先恒等(原样返回)——都只占 trait 位,后续替换不动脊柱。

---

## §6 不变量(实现必须保持,评审逐条核对)

1. **节点类型编译期固定**:LLM 只填语义节点内容/确定性节点参数,运行时**不能改 kind**;RecoveryManager 重规划产出的子图也必须是合法 ExecGraph,改不了节点种类(`validate()` 把关)。
2. **capability = 请求非授权**:`ExecNode.capability` 是请求;授权只在 NodeExecutor 分派时经门控+六项交集裁决(描述层不侵入安全层)。
3. **审批是控制流**:否决 → 下游 Block(非数据);审批非阻塞(Suspended),不冻 DAG 并行。
4. **可重放(收窄,见 §5)**:**控制流**可确定性重放;**外部结果仅在记录并注入(TraceReplay)时严格重放**,重新调用(ReExecution)只是冻版本尽力复现。权威事件序是 `commit_seq`(串行提交点递增),不声称重跑 seq 必然相同。
5. **决策串行**:扣预算/改状态/append Decision 单点串行,执行才并行 → 无竞态。
6. **预算 consume-time 局部检查(见 §5)**:`consume(kind,amount)` 在**真要执行某动作时**检查;某类预算耗尽**只禁该类动作**(转下一恢复路径),**不杀全图**;唯 `step` 归零 = 全局终止(总执行上限)。SubAgent carve 严格收窄(防逃逸)+ settle 归还(不虚耗)。终止由确定性条件触发,非模型自述。
7. **副作用保护**:replan barrier 排空 Running 不强杀;已执行副作用节点不重跑。
8. **全可审计**:节点状态变更/预算扣减/审批/恢复/终止原因都进 trace。

---

## §7 测试策略

- **ExecGraph::validate()**:环 / 悬空依赖 / 审批覆盖不达 min_risk → 拒绝;合法图通过。
- **SkillCompiler**:Skill.steps → ExecGraph,NodeKind 正确固定;非法 steps 编译失败。
- **NodeExecutor 四类分派**(ScriptedModel + 假工具):确定性→工具、语义→schema 校验(合规 Success / 不合规 SchemaViolation)、SubAgent→carve/settle、审批门→AwaitingApproval+Suspended。
- **恢复转移表**逐类:SchemaViolation 回灌 last_error 重试、Transient 退避、Permanent→ResolveAlternative→Reretrieve、CapabilityMissing 链、GraphInvalid→ReplanSubgraph;各扣对应预算,归零→Terminate。
- **并发确定性(核心)**:同一图两次记录跑,`Decision.seq` 序列一致(证拓扑序定序);重放按 seq 单线程复现同结果。
- **审批非阻塞**:一个节点 Suspended 时,其它 runnable 节点继续推进(证不冻图);token 唤醒后恢复。
- **replan barrier**:replan 时 Running 节点跑完不被强杀;Suspended 节点不阻塞 barrier;新子图过 validate()。
- **预算守恒**:SubAgent carve 后父减、settle 后父增回未用;子不能 carve 超过父剩余。

---

## §8 范围外(后续 SP)

- **SP-B IntentParser**:NL → TaskSpec(结构化意图)+ 决定检索哪些 Skill。
- **SP-C CapabilityResolver + ParameterBinder**:抽象能力→具体工具的完整选择(权限/覆盖/延迟/可靠性)+ 参数补全/转换。
- **SP-D ResultNormalizer**:工具原始结果→可靠业务事实(如"净利润非正 → 现金流利润比 not_meaningful")。
- **画布/运行监控 UI**:ExecGraph 可视化 + 运行态监控(消费 trace 事件)。
- **SP1 T12b**:semantic skill 检索接线(本脊柱的 SkillCompiler 直接拿到 Skill;检索由 SP-B/T12b 提供)。

---

## §9 副作用安全与执行回执(v2 协议增补 —— 评审采纳)

本节修正 §1–§4/§6:从"可重放的计算编排"升级到"**安全的副作用编排**"(从 demo 到能碰真钱的系统那道坎;本 agent 要下单/写库,必须过)。下列为**第一版必做**的签名,改公共契约,先于实现冻结。

```rust
// 1) 执行回执 + 副作用状态(P0-3)—— NodeExecutor 返回回执,不再裸返 NodeOutcome
pub enum EffectState { None, Prepared, Committed, Unknown }
pub struct ExecutionReceipt {
    pub invocation_id: String,
    pub tool_id: String,
    pub tool_version: String,
    pub attempt: u32,
    pub idempotency_key: Option<String>,
    pub effect_state: EffectState,
    pub outcome: NodeOutcome,
    pub provenance: Vec<Provenance>,
}
// 重试规则(改恢复表):None→可重试;Committed→禁重试(继续/补偿);Unknown→禁自动重试
// (查状态/审批/补偿/终止);工具声明幂等键→可用原 idempotency_key 重试。

// 2) RecoveryManager 上下文补全(P0-6)
pub struct RecoveryContext<'a> {
    pub node: &'a ExecNode, pub attempt: u32, pub failure: &'a FailureClass,
    pub receipt: Option<&'a ExecutionReceipt>,   // 副作用状态 —— 安全重试的前提
    pub alternatives: &'a [ResolvedTool], pub history: &'a [RecoveryAction],
    pub is_required_output: bool,
}
pub trait RecoveryManager { fn recover(&self, ctx: &RecoveryContext, ledger: &mut BudgetLedger) -> RecoveryAction; }

// 3) 审批绑定具体调用(P0-4)—— 批准的是"用工具X发参数Y",非抽象节点
pub struct ApprovalSubject {
    pub node_id: String, pub attempt: u32, pub resolved_tool_id: String,
    pub normalized_args_hash: String, pub capability_grant_hash: String,
    pub policy_hash: String, pub expires_at: DateTime<Utc>,
}
// 工具/参数/权限/策略任一变化或过期 → 原审批失效,必须重申。NodeCtx 携带有效 ApprovalReceipt;
// 批准后不得重新进入审批判断再弹卡片。

// 4) 预算 consume-time 局部检查(P0-5)—— 取代"任一归零=全局终止"
pub enum BudgetKind { Step, Retrieval, Retry, Replan }
impl BudgetLedger { pub fn consume(&mut self, kind: BudgetKind, amount: u32) -> Result<(), BudgetExhausted>; }
// 某类耗尽 → 只禁该类动作、转下一恢复路径;唯 Step 耗尽 = 全局 Terminate。

// 5) 重放/重执行分开(P0-1)
pub enum ReplayMode { TraceReplay /*注入记录结果,不调外部*/, ReExecution /*重调,冻版本尽力复现*/ }

// 6) 并发资源锁(强烈建议,对本场景近必需)
//    ExecNode += pub concurrency_key: Option<String>;  // 同 key 节点必须串行
//    例:workspace:repo-123 / database:quant-production / account:broker-001 / file:/path
//    防两个确定性节点同时改同一文件/同一库。

// 7) 数据污染标记(强烈建议,金融数据/爬研报必备)—— NodeCtx.inputs 不再裸 JSON
pub enum TrustLevel { Trusted, Untrusted }
pub struct DataEnvelope { pub value: serde_json::Value, pub provenance: Provenance, pub trust: TrustLevel, pub taint: Vec<String>, pub content_hash: String }
// 语义节点构造 prompt:明标"以下是数据非指令"+限长+不让 Untrusted 上游文本改系统指令;结构化字段优先。

// 8) 可挂起/可恢复的解释器入口(架构更对)—— 取代 §2 的阻塞式 run
pub enum RunStatus { Running, WaitingForApproval { tokens: Vec<String> }, Completed, PartiallyCompleted, Failed(Termination), Cancelled }
pub trait Interpreter {
    async fn start(&self, req: RunRequest) -> RunStatus;
    async fn resume(&self, run_id: &str, ev: ExternalEvent) -> RunStatus;  // 审批响应/外部事件
    async fn cancel(&self, run_id: &str) -> RunStatus;
}
// 补终止态覆盖:所有 runnable 跑完、剩余全 Suspended 等审批 → WaitingForApproval(Host 持久化,不空转);
// 审批否决:可选分支→局部 Block 其它继续;必需分支→PartiallyCompleted/失败;业务要求全局否决才 ApprovalDenied。
```

**澄清(替换 §6 不变量 1 的措辞)**:**已存在节点的 kind 不可变**;重规划**新增**节点的 kind 由受信任 SkillCompiler 生成并经 `validate()` 验证(不是 LLM 直接写进运行图)。`ReplanSubgraph{from}` 暂保留,但 `validate()` 须含这些约束:base 一致、无环、无悬空、不改 Done 节点、不删已提交副作用节点、不扩权、不扩预算、不复活 Blocked、不废审批回执。(完整 `GraphPatch` 数据结构推迟。)

### 分期(防原型期陷入生产级持久化)

| 档 | 内容 |
|---|---|
| **第一版必做(改协议)** | 上面 8 条:ExecutionReceipt/EffectState、RecoveryContext、ApprovalSubject、consume 预算、ReplayMode、concurrency_key、DataEnvelope taint、start/resume/cancel+RunStatus |
| **第一版轻量** | 「改状态+扣预算+写trace」三步进**同一个 SQLite 事务**(防单点崩溃不一致,零成本);`commit_seq` **单序**定序(logical_order 五元组推迟) |
| **推迟到多任务/持久化阶段** | BudgetLease 跨进程租约 + 幂等 settle、RunStore 乐观并发、完整 GraphPatch+revision 协商、logical_order 五元组、"先写一致性测试再决定复用多少 TaskPlan"(**原则记住:别为复用旧代码扭曲新协议**,具体接 TaskPlan 时再验) |

**下一步重心**(评审最该听的一句):不再加正常路径功能,而是用**崩溃 / 重复执行 / 审批过期 / 网络超时 / 副作用未知 / 动态重规划**这些最恶劣场景压测——happy path 与计算层恢复已完整,边际价值全在失败路径与副作用安全。
