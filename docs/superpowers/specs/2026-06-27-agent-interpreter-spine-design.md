# AgentInterpreter 脊柱(SP-A)设计 — v3(单一权威协议)

**状态:** 设计评审中(协议待冻结:consolidation + 协议补全完成、故障注入测试通过后冻结)
**日期:** 2026-06-27
**分解:** AgentInterpreter 运行时的 **SP-A(脊柱)**;SP-B(IntentParser)/SP-C(CapabilityResolver+ParameterBinder)/SP-D(ResultNormalizer)各自立 spec。

**目标:** 把 Skill 从"高级 Prompt"升级为**可编译、可执行、可审计、可重放、副作用安全**的程序。控制流是一等数据对象(ExecGraph,类型化 DAG),解释器按节点类型确定性执行;LLM 只在语义节点填内容,**不能改图结构与权限**;**有副作用的动作只能在确认副作用状态后才决定重试/补偿**(碰真钱的硬边界)。

**架构:** 两层——`interpreter-protocol`(纯契约,本文 §2 = **唯一权威定义**)与 `interpreter-runtime`(实现,复用 `autonomy.TaskPlan` 的依赖/checkpoint,适配层接入)。**执行并行、决策串行**;`commit_seq` 为权威事件序;重放分 `TraceReplay`(注入记录结果,严格)与 `ReExecution`(冻版本,尽力复现)。

> **v3 变更**:消除 v2 的"§2 旧定义 + §9 修正"双重权威 —— §2 现为唯一权威,§9 降为设计理由+分期。补全副作用恢复动作、幂等调用身份、审批按调用世代复用、验证器三拆、语义节点强制无副作用、taint 枚举、资源锁模板、SubAgent 崩溃 fail-closed。

---

## §0 范围

**SP-A 内**:`interpreter-protocol`(§2 全部类型+trait+3 验证器)+ `interpreter-runtime`(SkillCompiler、类型化 NodeExecutor 四类分派、Evaluator、RecoveryManager、Interpreter start/resume/cancel、并发/确定性、SQLite 单事务 checkpoint)+ Skill 加 `steps`。

**不在 SP-A**:SP-B/C/D 完整实现(脊柱只调 trait,minimal 占位)、画布 UI、生产级持久化(见 §8 分期)。

**红线**:节点 kind 编译期固定、运行时 LLM 不可改;`capability` 请求非授权;有副作用动作按 `EffectState` 决定重试;审批不可被第三方 Skill 绕过;重放诚实(控制流确定 / 外部结果仅记录注入时严格)。

---

## §1 两层结构与主循环

**Layer 1 `interpreter-protocol`(§2 唯一权威)**;**Layer 2 `interpreter-runtime`**:运行时**适配** `autonomy.TaskPlan` 的依赖图/节点状态/checkpoint(**不直接复用其语义**——先写一致性测试,别为复用旧码扭曲新协议);类型化 NodeExecutor 按 kind 分派;SkillCompiler:Skill.steps→ExecGraph;`workflow.WorkflowGraph` 作画布视图(编译期双向投影,运行时 replan 子图单向)。

**主循环终止条件(取代旧"任一预算归零即终止"):**
```
start(RunRequest) → SkillCompiler.compile → ExecGraph → GraphValidator.validate_structure
loop（执行并行，决策串行）:
  调度 runnable(deps 满足 ∧ 非 Suspended ∧ 资源锁可得 ∧ 受 ConcurrencyLimits)→【并行】execute → ExecutionReceipt
  【串行提交点】按 commit_seq 处理每个回执(同一 SQLite 事务:改状态+扣预算+写 trace):
    Evaluator.evaluate → Pass:Done,输出可用
                       → NeedsRecovery(class):RecoveryManager.recover(ctx,ledger) 取动作
                       → Block:下游 Blocked   → Terminate
  终止判定:
    所有【必需】节点 Done                          → Completed
    无 runnable 且存在 Suspended(等审批)         → WaitingForApproval{tokens}(Host 持久化,不空转)
    某类恢复动作所需预算不足 → 尝试下一恢复路径;无可用路径 → Terminate
    Step 预算耗尽                                  → StepExhausted(全局)
    必需节点不可恢复                                → Failed
resume(run_id, ExternalEvent) / cancel(run_id) 由 Host 在审批响应/取消时调用。
```

---

## §2 协议(唯一权威定义,实现以本节为准)

### 2.1 图与节点

```rust
pub enum NodeKind { Deterministic, Semantic, SubAgent }

/// 副作用等级 —— 驱动审批/恢复/并发/语义节点约束。
pub enum SideEffectClass { Pure, ReadOnly, Reversible, Irreversible }

pub enum AccessMode { SharedRead, ExclusiveWrite }
/// 资源锁【模板】:很多锁键(account:600519.SH / file:X)只有参数绑定后才知道 →
/// 由 Runtime 解析,不信任 Skill 直接写最终锁键。
pub struct ResourceClaimTemplate { pub namespace: String, pub key_from_param: Option<String>, pub access: AccessMode }
pub struct ResolvedResourceClaim { pub key: String, pub access: AccessMode } // 参数绑定后由 Runtime 生成

pub enum ApprovalMode { Never, OncePerInvocation, OncePerNode, Always }
pub struct ApprovalPolicy { pub reason: String, pub mode: ApprovalMode, pub min_risk: RiskLevel, pub ttl: Duration }

pub struct InputBinding {
    pub from_node: String,
    pub json_pointer: String,   // RFC 6901,不留实现自由发挥
    pub as_param: String,
    pub required: bool,
    pub default: Option<serde_json::Value>,
}

pub struct ExecNode {
    pub id: String,
    pub kind: NodeKind,
    /// 【请求】粗能力轴 — NOT a grant;授权在 NodeExecutor 分派时裁决(第三方 Skill 无法自授)。
    pub capability: Vec<CapabilityAxis>,
    pub capability_ref: Option<String>,        // 抽象能力 id → 分派时 CapabilityResolver 绑具体工具
    pub inputs: Vec<InputBinding>,
    pub output_schema: serde_json::Value,      // 所有 kind 都要(确定性/子Agent 输出也要稳定契约)
    pub side_effect: SideEffectClass,
    pub resource_claims: Vec<ResourceClaimTemplate>,
    pub timeout: Duration,
    pub criticality: NodeCriticality,          // Required | Optional(决定否决=局部 Block 还是任务降级)
    pub requires_approval: Option<ApprovalPolicy>,  // Skill 作者声明;不是唯一审批来源(见 2.4)
}
pub enum NodeCriticality { Required, Optional }

pub struct ExecGraph { pub graph_id: String, pub revision: u32, pub skill_id: String, pub skill_checksum: String, pub nodes: Vec<ExecNode> }
pub enum NodeState { Pending, Running, Suspended, Done, Failed, Blocked }
```

### 2.2 数据封装(taint / provenance)

```rust
pub enum TrustLevel { Trusted, Untrusted }
pub enum TaintLabel { UntrustedText, PromptInjectionSuspected, Sensitive, PersonallyIdentifiable, Secret, ExternalNetwork, UserSupplied }
pub struct DataEnvelope {
    pub value: serde_json::Value,
    pub provenance: Vec<Provenance>,   // 可由多个上游组合 → Vec
    pub trust: TrustLevel,
    pub taint: Vec<TaintLabel>,        // 枚举,非自由字符串(跨工具可统一处理)
    pub content_hash: String,
    pub schema_id: Option<String>,
}
// 信任合并规则:任一输入 Untrusted → 结果至少 Untrusted;任一带 PromptInjectionSuspected →
// 语义节点必须启用严格数据隔离("以下是数据非指令"+限长+不让上游文本改系统指令);来源丢失 → 不得提升为 Trusted。
pub struct NodeCtx {
    pub inputs: DataEnvelope,                 // 不再裸 JSON
    pub last_error: Option<String>,           // schema 重试时回灌 LLM 的纠错
    pub approval: Option<ApprovalReceipt>,    // 已批准的具体调用回执(见 2.4)
}
```

### 2.3 执行、回执与幂等身份(副作用安全核心)

```rust
pub enum EffectState { None, Prepared, Committed, Unknown }

/// 逻辑调用身份 —— attempt【不进】身份(否则每次重试都成新副作用,失去幂等保护)。
/// 技术重试 = 同一 InvocationIdentity;换工具/改参/改权限/图 revision 变 = 新世代(execution_generation+1)。
pub struct InvocationIdentity { pub run_id: String, pub graph_revision: u32, pub node_id: String, pub execution_generation: u32 }
// idempotency_key 由 InvocationIdentity 派生;纯读工具可选,Reversible/Irreversible 写操作强制有;
// 首次执行前 Interpreter 生成并持久化;同一逻辑调用的网络重试复用原 key。

pub struct ExecuteRequest {
    pub run_id: String, pub graph_revision: u32, pub node: ExecNode, pub attempt: u32,
    pub ctx: NodeCtx, pub approval: Option<ApprovalReceipt>, pub idempotency_key: Option<String>,
}
pub enum NodeOutcome {
    Success(serde_json::Value), SchemaViolation { detail: String },
    ToolError(ExecutionError), CapabilityMissing, Denied, AwaitingApproval { token: String },
}
pub struct ExecutionReceipt {
    pub invocation_id: String, pub tool_id: String, pub tool_version: String, pub attempt: u32,
    pub idempotency_key: Option<String>, pub effect_state: EffectState,
    pub outcome: NodeOutcome, pub provenance: Vec<Provenance>,
}
```

### 2.4 审批(绑定具体调用,可被复用,不可被绕过)

```rust
pub struct ApprovalSubject {
    pub run_id: String, pub graph_revision: u32, pub node_id: String,
    pub invocation_generation: u32,        // 绑世代而非 attempt → 同一逻辑调用的技术重试复用审批
    pub resolved_tool_id: String, pub normalized_args_hash: String, pub idempotency_key_hash: Option<String>,
    pub capability_grant_hash: String, pub policy_hash: String, pub expires_at: DateTime<Utc>,
}
pub struct ApprovalReceipt { pub subject: ApprovalSubject, pub approved_at: DateTime<Utc> }
// 工具/参数/权限/策略/图revision/世代 任一变化或过期 → 原审批失效,重申。技术重试(attempt+1,世代不变)复用。
// 审批【触发】= 多方取最严:effective = max(skill.requires_approval, system_policy, tenant/user_policy,
//   tool_requirement, env_policy, side_effect 达系统强制审批级)。第三方 Skill 不填 requires_approval 也绕不过。
```

### 2.5 判定 / 恢复 / 预算 / 终止

```rust
pub enum FailureClass {
    SchemaViolation(String), ToolError(ExecutionError), CapabilityMissing,
    InsufficientEvidence(String), PreconditionFailed(String), PostconditionFailed(String), GraphInvalid(GraphError),
}
pub enum Verdict { Pass(StepEvidence), NeedsRecovery(FailureClass), Block, Terminate(Termination) }

pub enum RecoveryAction {
    RetrySameNode { delay: Duration, reuse_idempotency_key: bool },  // 仅 EffectState=None
    QueryInvocationStatus { invocation_id: String },                 // Unknown → 先查真实副作用状态
    CommitPrepared { invocation_id: String },                        // Prepared → 提交
    RollbackPrepared { invocation_id: String },                      // Prepared → 回滚
    Compensate { invocation_id: String, compensation_ref: String },  // Committed → 补偿(不能重试)
    RequestHumanDecision { reason: String },                         // Unknown/高危 → 人工
    ResolveAlternative, Reretrieve, ReplanSubgraph { from: String }, Terminate(Termination),
}
pub struct RecoveryContext<'a> {
    pub node: &'a ExecNode, pub attempt: u32, pub failure: &'a FailureClass,
    pub receipt: Option<&'a ExecutionReceipt>,    // 副作用状态 —— 安全重试前提
    pub alternatives: &'a [ResolvedTool], pub history: &'a [RecoveryAction],
    pub graph_revision: u32, pub is_required_output: bool,
}

pub enum BudgetKind { Step, Retrieval, Retry, Replan }
pub struct BudgetLedger { pub step: u32, pub retrieval: u32, pub retry: u32, pub replan: u32 }
impl BudgetLedger {
    /// consume-time 局部检查:某类不足只禁该类动作(返 Err 转下一恢复路径);唯 Step 耗尽 = 全局终止。
    pub fn consume(&mut self, kind: BudgetKind, amount: u32) -> Result<(), BudgetExhausted>;
    pub fn carve(&mut self, child: BudgetLedger) -> Result<BudgetLedger, BudgetExhausted>; // 子≤父剩余,父扣减
    pub fn settle(&mut self, child_remaining: BudgetLedger); // 子正常退出归还;崩溃未确认 → 不归还(fail-closed,见 §8)
}
pub enum Termination { Completed, BudgetExhausted(BudgetKind), StepExhausted, ApprovalDenied, Unrecoverable(String) }
pub enum ReplayMode { TraceReplay, ReExecution }
pub enum RunStatus { Running, WaitingForApproval { tokens: Vec<String> }, Completed, PartiallyCompleted, Failed(Termination), Cancelled }
```

### 2.6 trait + 三验证器 + 并发/trace

```rust
pub trait SkillCompiler { fn compile(&self, skill: &SkillManifest, task: &TaskSpec) -> Result<ExecGraph, CompileError>; }
pub trait NodeExecutor  { async fn execute(&self, req: &ExecuteRequest) -> ExecutionReceipt; }  // resolve→bind→门控→按kind运行,产回执
pub trait Evaluator     { fn evaluate(&self, node: &ExecNode, receipt: &ExecutionReceipt) -> Verdict; } // 判业务成功条件
pub trait RecoveryManager { fn recover(&self, ctx: &RecoveryContext, ledger: &mut BudgetLedger) -> RecoveryAction; }
pub trait Interpreter {
    async fn start(&self, req: RunRequest) -> RunStatus;
    async fn resume(&self, run_id: &str, ev: ExternalEvent) -> RunStatus;
    async fn cancel(&self, run_id: &str) -> RunStatus;
}

// 三验证器(validate() 不能既看图又看运行态又看权限 → 拆三个职责)
pub trait GraphValidator           { fn validate_structure(&self, g: &ExecGraph) -> Result<(), GraphError>; }       // 无环/无悬空/Semantic必Pure/审批覆盖
pub trait GraphTransitionValidator { fn validate_transition(&self, cur: &RunSnapshot, cand: &ExecGraph) -> Result<(), TransitionError>; } // 不改Done/不删Committed/不复活Blocked/base一致
pub trait PolicyValidator          { fn validate_authority_delta(&self, cur: &AuthorityEnvelope, cand: &ExecGraph) -> Result<(), PolicyError>; } // 不扩权/不扩预算/不废审批回执

// 并发与可重放
pub struct ConcurrencyLimits { pub semantic: usize, pub deterministic: usize, pub subagent: usize }
pub struct LogicalOrder { pub graph_revision: u32, pub topo_rank: u32, pub node_id: String, pub attempt: u32, pub phase: DecisionPhase }
pub enum TraceEvent {
    Decision { commit_seq: u64, logical_order: LogicalOrder, kind: DecisionKind }, // commit_seq 权威序;logical_order 供比较/展示
    Execution { node: String, at: DateTime<Utc>, ev: ExecEvent },                  // 并行、可序列化墙钟、仅记录
}
```

**Skill 加 steps**:`SkillManifest += steps: Vec<SkillStep>`,`SkillStep{id, kind, capability_ref, capability, output_schema, side_effect, resource_claims, timeout, requires_approval?, inputs}`;进 `compute_checksum`。SkillCompiler 据此定 NodeKind(运行时不可改)。

---

## §3 执行语义 + 恢复表

**审批前置门(任何 kind 之前)**:`effective_approval`(§2.4 多方取严)命中 → NodeExecutor **比对** `NodeCtx.approval.subject` 的 `resolved_tool_id / normalized_args_hash / capability_grant_hash / policy_hash / invocation_generation` 与当前调用是否全等且 `expires_at` 未过期:全等→放行;否则(无回执/任一 hash 不符/已过期)→ 作废并返回 `AwaitingApproval{token}`(**不阻塞**),节点 `Suspended`,继续调度其它节点。**(这是 P0-4 的实际生效点:ApprovalSubject 定义"绑什么",此处比对才是"绑定如何被强制"。)**

**按 kind 分派:**
- **Deterministic**:CapabilityResolver 解析 → ParameterBinder 绑(JSON Pointer)→ PolicyEnforcer(门控+六项交集)→ 运行工具 → 产 `ExecutionReceipt`(含 `effect_state`)。
- **Semantic**:**强制 `side_effect=Pure`**(`validate_structure` 直接拒 `Semantic ∧ !Pure`)——只调模型、不调工具、不产授权、不改图;组 prompt(注入 `last_error` + 按 taint 做数据隔离)→ 一次 schema 约束 LLM → 校验 `output_schema` → `Success`/`SchemaViolation`。
- **SubAgent**:`父.carve(子预算)` → `DelegationGrant` + 子级 PolicyEnforcer 下跑 → 所有副作用各留独立 `ExecutionReceipt` → `父.settle(子剩余)`(崩溃未确认不归还,§8)。

**恢复表(输入:`RecoveryContext`,`ctx.receipt.effect_state` 可见;Evaluator 分类 → RecoveryManager 定动作+扣预算):**
| 情形 | 动作 |
|---|---|
| `ToolError`,`EffectState=None` | `RetrySameNode{退避, reuse_idempotency_key:true}`(Transient)/ `ResolveAlternative`→`Reretrieve`(Permanent),受 `retry`/`retrieval` |
| `EffectState=Committed` | **禁重试** → `Compensate` 或继续(下游处理) |
| `EffectState=Prepared` | `CommitPrepared` 或 `RollbackPrepared` |
| `EffectState=Unknown` | **禁自动重试** → `QueryInvocationStatus` → 仍未知 `RequestHumanDecision` |
| `SchemaViolation` | `RetrySameNode{delay:0}` 回灌 `last_error`,受 `retry` |
| `CapabilityMissing` | `ResolveAlternative`(免费)→ `Reretrieve`(扣 `retrieval`)→ Terminate |
| `InsufficientEvidence`/`PreconditionFailed` | `Reretrieve` / `ReplanSubgraph` / Terminate(看预算与历史) |
| `GraphInvalid` | `ReplanSubgraph{from}`(扣 `replan`)→ Terminate |
| 某类预算不足 | 转下一恢复路径;无可用 → Terminate(唯 `Step` 耗尽 = 全局) |

---

## §4 并发与确定性

**执行并行、决策串行**:`execute()` 并行(受 `ConcurrencyLimits`,Semantic 默认 1-2 单 llama-server;受 `ResolvedResourceClaim` 同 key 串行);`evaluate→recover→consume→改状态→写 trace` 全在串行提交点、**同一 SQLite 事务**(改状态+扣预算+写 Decision 原子,防单点崩溃不一致)。

**可重放(诚实)**:`commit_seq` 是串行提交点递增的**权威事件序**;`logical_order` 仅供比较/展示。
- **TraceReplay**:不调外部,**注入已记录的 `ExecutionReceipt`/Decision**,按 commit_seq 重建 → `RunState`/`NodeState`/`BudgetLedger`/输出 hash **完全一致**。
- **ReExecution**:重调,只冻结(模型名/版本/参数、system prompt hash、Skill checksum、工具版本/输入、数据快照、候选集、resolver 结果、env 白名单、依赖版本、workspace 快照)→ **尽力复现,不要求外部结果逐字相同**。
- **不声称重跑 commit_seq 必然一致**。

**replan = barrier**:停调新节点 → 让 Running 跑完(**不强杀**;Suspended 不等)→ 新子图过 `validate_structure`+`validate_transition`+`validate_authority_delta` → 合法才接入。

---

## §5 接合(全复用)

PolicyEnforcer=`evaluate_invocation`+`effective_tools`;SubAgent=`DelegationGrant`+`carve/settle`;Approval=`ApprovalCard`(token 唤醒 Suspended);CapabilityResolver=`CapabilityCatalog.resolve`+工具索引;ExecutionRuntime=**适配** `autonomy.TaskPlan`(先一致性测试再定复用边界);画布=`WorkflowGraph`;trace=SP2 审计链原料。

---

## §6 不变量

1. **节点 kind**:已存在节点 kind 不可变;replan 新增节点 kind 由 SkillCompiler 生成、经三验证器校验(非 LLM 直写运行图)。
2. **capability=请求非授权**;授权只在分派裁决。
3. **副作用安全**:有副作用动作的重试/补偿**必须基于 `EffectState`**;`Committed` 禁重试;`Unknown` 禁自动重试。幂等键由 `InvocationIdentity` 派生,`attempt` 不入身份。
4. **审批不可绕过、可复用**:多方取严触发;绑具体调用世代;技术重试复用、真变更重申;Semantic 节点恒 `Pure`。
5. **可重放诚实**:控制流确定;外部结果仅 TraceReplay 注入时严格;`commit_seq` 权威。
6. **预算**:`consume` 局部检查,某类耗尽只禁该类;唯 `Step` 耗尽全局终止;carve 单调收窄 + settle 归还(崩溃 fail-closed)。
7. **原子性**:改状态+扣预算+写 trace 同一 SQLite 事务。
8. **数据污染**:taint 合并单调(Untrusted 传染);来源丢失不得升 Trusted;语义节点对 `PromptInjectionSuspected` 严格隔离。
9. **全可审计**:状态/预算/审批/恢复/终止进 trace。

---

## §7 故障注入测试矩阵(SP-A 发布门槛)

不再加正常路径;发布门槛 = 下列全过:

| 场景 | 必须结果 |
|---|---|
| 写库成功后网络超时 | `EffectState=Unknown`,不自动重试 |
| 同一幂等键重复提交 | 副作用只发生一次 |
| 审批后参数被改 | 审批失效,重申 |
| 审批过期 | 不执行 |
| 技术重试(attempt+1,世代不变) | 复用审批,不重弹卡片 |
| Semantic 输出不合 schema | 回灌错误受限重试 |
| 进程在扣预算后崩溃 | SQLite 恢复后预算与 trace 一致 |
| 进程在工具完成、写回执前崩溃 | 进入 Unknown,不盲目重跑 |
| 两节点同时写同一资源 | concurrency lock 强制串行 |
| 存在 Suspended 节点 | 无关分支继续 |
| 全部剩余 Suspended | 返回 WaitingForApproval,不空转 |
| Replan 删 Committed 节点 / 扩权 | 拒绝 |
| 子 Agent 异常退出 | 未确认预算不归还(fail-closed) |
| TraceReplay | 状态/预算/结果 hash 完全一致 |
| ReExecution | 版本冻结,不要求结果逐字相同 |
| Semantic 节点声明非 Pure | `validate_structure` 拒绝 |

---

## §8 分期(防原型期陷入生产级持久化)

| 档 | 内容 |
|---|---|
| **第一版必做(本 spec 协议)** | §2 全部协议 + §3 副作用恢复表 + §7 故障矩阵全过 |
| **第一版轻量** | 改状态+扣预算+写trace 进**单个 SQLite 事务**;`commit_seq` 单序(logical_order 已在协议但比较用) |
| **推迟(多任务/持久化阶段)** | BudgetLease 跨进程租约 + 幂等 settle、RunStore 乐观并发、完整 GraphPatch + revision 协商、子 Agent 崩溃精确结算(第一版 fail-closed 不归还);TaskPlan 复用边界由一致性测试决定 |

---

## §9 设计理由 + 范围外(无第二套定义)

**理由**:控制流升为类型化 DAG → graph-as-trace(计划即 trace 骨架);四类节点 + kind 编译期固定 → model-proposes/kernel-decides 成类型保证;EffectState/回执 → 从"可重放计算编排"到"安全副作用编排"(碰真钱的坎);执行并行/决策串行 + commit_seq → 可重放;审批绑具体调用 + 多方取严 → 第三方学件不可绕过。

**范围外(后续 SP)**:SP-B IntentParser、SP-C CapabilityResolver+ParameterBinder、SP-D ResultNormalizer、画布/运行监控 UI、SP1 T12b skill 检索接线、§8 推迟项。
