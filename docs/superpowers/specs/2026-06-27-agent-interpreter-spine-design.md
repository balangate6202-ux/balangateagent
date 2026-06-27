# AgentInterpreter 脊柱(SP-A)设计 — v3(单一权威协议)

**状态:** ✅ **SP-A 协议冻结(v6)**。§2 为概念性类型参考(v5 冻结)。**实现期的权威修正契约在实施计划 v3 §A1–A14**(`docs/superpowers/plans/2026-06-27-sp-a-agent-interpreter-spine-v3.md`):七项安全语义收敛(按 NodeKind 分派执行器解析 / 六域授权+证据覆盖工具与模型 / 真实按值参数绑定 / 多方策略保留 mode-ttl-risk 且 risk 取严修正 / 纯签名审批无 token / SinkClass taint / 单一预算账本+原子 WAL+原子恢复事务+持久 PendingRecovery / Skill 常量信任取决于程序来源 SkillSupplied / 敏感负载加密)。**类型单一归属**:凡 v3 §A 修正或新增的类型(ExecutorTarget/GrantEvidence/CapabilityGrant{target,evidence}/ApprovalRiskRule/SinkClass/ProgramProvenance/PendingRecovery/RuntimeFeatures/PayloadProtector 等),v3 §A 为权威;§2 与之冲突处以 v3 §A 为准。下一步:Phase 0–6 编码,Task 6.3 后代码安全审计,再做 Phase 7–8。
**日期:** 2026-06-27
**分解:** AgentInterpreter 运行时的 **SP-A(脊柱)**;SP-B(IntentParser)/SP-C(CapabilityResolver+ParameterBinder)/SP-D(ResultNormalizer)各自立 spec。

**目标:** 把 Skill 从"高级 Prompt"升级为**可编译、可执行、可审计、可重放、副作用安全**的程序。控制流是一等数据对象(ExecGraph,类型化 DAG),解释器按节点类型确定性执行;LLM 只在语义节点填内容,**不能改图结构与权限**;**有副作用的动作只能在确认副作用状态后才决定重试/补偿**(碰真钱的硬边界)。

**架构:** 两层——`interpreter-protocol`(纯契约,本文 §2 = **唯一权威定义**)与 `interpreter-runtime`(实现,复用 `autonomy.TaskPlan` 的依赖/checkpoint,适配层接入)。**执行并行、决策串行**;`commit_seq` 为权威事件序;重放分 `TraceReplay`(注入记录结果,严格)与 `ReExecution`(冻版本,尽力复现)。

> **v3 变更**:消除 v2 双重权威 —— §2 唯一权威。补全副作用恢复动作、幂等调用身份、审批按调用世代复用、验证器三拆、语义节点强制无副作用、taint 枚举、资源锁模板。
>
> **v5 变更(冻结轮,6 条 + 清理)**:① AwaitingApproval 携带并持久化 `PreparedInvocation`(恢复不重 prepare);② `prepared_at/expires_at/policy_epoch/authority_epoch/prepared_hash` + `revalidate()` 堵 TOCTOU;③ ApprovalSubject 用 `executor_fingerprint`(Tool/Model/SubAgent 同一审批协议);④ 崩溃 Unknown 按 `side_effect` 分流(Pure/ReadOnly 可重试),超时/取消同规则;⑤ Interpreter 运行到静止点 `QuiescentRunStatus` + `status()`,`WaitingForHuman` 泛化审批;⑥ InputBinding `InputSource`(Task/Node/Constant/SecretRef)+ 放宽 Required 规则(只约束必需输入)。清理:NodeOutcome 去掉 prepare 阶段结果、`PrepareError` Transient/Permanent、全协议 Hash 规范(JCS+BLAKE3+小写hex)、审批签名加 `key_id/algorithm`、TraceEnvelope 加 `run_id`、审计脱敏(`PreparedInvocationDigest`)、多锁按序获取。
>
> **v4 变更(4 条冻结条件)**:① **NodeExecutor 拆 prepare/execute 两阶段**(调度器在 execute 前拿 PreparedInvocation 加锁/查审批,解循环依赖);② **WAL 两事务**(执行前落 `InvocationStarted`,封死"工具完成但回执丢失"崩溃窗口 → 恢复判 `Unknown`);③ **DataEnvelope 贯穿**(输出也是 DataEnvelope、`NodeCtx.inputs` 参数级 map、taint sink 规则);④ **恢复操作走标准管线**(`RecoveryInvocation` 经 prepare→execute,补偿不旁路审计)。另:动态改图 v1 移除(方案 A);ApprovalReceipt 加签名 + 按 id 从 store 读;ExecutorIdentity 取代裸 tool_id;SubAgentExecutionSummary 表混合 EffectState;ExecNode 加 pre/postconditions;ExecGraph 加 protocol/compiler/task_spec 元数据;Termination 去重;三类节点措辞更正。

---

## §0 范围

**SP-A 内**:`interpreter-protocol`(§2 全部类型+trait+3 验证器)+ `interpreter-runtime`(SkillCompiler、类型化 NodeExecutor 三类分派 prepare/execute 两阶段、Evaluator、RecoveryManager、Interpreter start/resume/cancel、并发/确定性、SQLite WAL 两事务 checkpoint)+ Skill 加 `steps`。

**不在 SP-A**:SP-B/C/D 完整实现(脊柱只调 trait,minimal 占位)、画布 UI、生产级持久化(见 §8 分期)。

**红线**:节点 kind 编译期固定、运行时 LLM 不可改;`capability` 请求非授权;有副作用动作按 `EffectState` 决定重试;审批不可被第三方 Skill 绕过;重放诚实(控制流确定 / 外部结果仅记录注入时严格)。

---

## §1 两层结构与主循环

**Layer 1 `interpreter-protocol`(§2 唯一权威)**;**Layer 2 `interpreter-runtime`**:运行时**适配** `autonomy.TaskPlan` 的依赖图/节点状态/checkpoint(**不直接复用其语义**——先写一致性测试,别为复用旧码扭曲新协议);类型化 NodeExecutor 按 kind 分派;SkillCompiler:Skill.steps→ExecGraph;`workflow.WorkflowGraph` 作画布视图(编译期双向投影,运行时 replan 子图单向)。

**主循环终止条件(取代旧"任一预算归零即终止"):**
```
start(RunRequest) → SkillCompiler.compile → ExecGraph → GraphValidator.validate_structure
loop（执行并行，决策串行）:
  调度 runnable(deps 满足 ∧ 非 Suspended):prepare → 加锁(资源锁可得 ∧ ConcurrencyLimits)
    → 【事务一】Running+consume(Step)+InvocationStarted → 【并行】execute → ExecutionReceipt
  【串行提交点】按 commit_seq 处理每个回执(【事务二】InvocationFinished+evaluate+改状态+Decision):
    Evaluator.evaluate → Pass:Done,输出可用
                       → NeedsRecovery(class):RecoveryManager.recover(ctx,ledger) 出意图 → Runtime 走管线执行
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
// v6: 取严合并用 ApprovalRiskRule(AnyRisk>MediumOrAbove>HighOnly,越低阈值越严)替代 min_risk 的 max 语义 —— 见 plan v3 §A4(权威)。

pub enum InputSource {
    Task { json_pointer: String },                       // 首节点:来自 TaskSpec / 用户输入
    Node { node_id: String, json_pointer: String },      // 上游节点输出
    Constant { value: serde_json::Value },
    SecretRef { secret_id: String },                     // 不内联密钥,运行时解析
}
pub struct InputBinding {
    pub source: InputSource,
    pub as_param: String,
    pub required: bool,
    pub default: Option<serde_json::Value>,
    // json_pointer 用 RFC 6901。绑定为 required:false 或带 default 时,可依赖 Optional 上游(见 validate_structure)。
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
    // 业务成功标准(output_schema 只验结构,判不了"有效样本≥10/含交易成本/截止日正确"):
    pub preconditions: Vec<ConditionSpec>,     // 执行前确定性前置
    pub postconditions: Vec<ConditionSpec>,    // 执行后确定性后置(Evaluator 据此判 Insufficient/Postcondition)
    pub evaluator_ref: Option<String>,         // 复杂但可复现的领域校验(SP-D 提供;脊柱只调)
}
pub enum NodeCriticality { Required, Optional }
/// 确定性业务条件:如 {NumericMin, /effective_samples, 10} / {Equals, /validation_passed, true}
pub struct ConditionSpec { pub kind: ConditionKind, pub json_pointer: String, pub value: serde_json::Value }
pub enum ConditionKind { NumericMin, NumericMax, Equals, Exists }

pub struct ExecGraph {
    pub graph_id: String, pub revision: u32,
    pub protocol_version: String, pub compiler_version: String, // ReExecution 需冻结编译产物来源
    pub task_spec_hash: String,                                  // 证明同一 TaskSpec+编译器产生此图
    pub skill_id: String, pub skill_checksum: String, pub nodes: Vec<ExecNode>,
}
pub enum NodeState { Pending, Running, Suspended, Done, Failed, Blocked }
```

### 2.2 数据封装(taint / provenance)

```rust
pub enum TrustLevel { Trusted, Untrusted }
pub enum TaintLabel { UntrustedText, PromptInjectionSuspected, Sensitive, PersonallyIdentifiable, Secret, ExternalNetwork, UserSupplied, SkillSupplied /* v6: 见 plan v3 §A7 */ }
pub struct DataEnvelope {
    pub value: serde_json::Value,
    pub provenance: Vec<Provenance>,   // 可由多个上游组合 → Vec
    pub trust: TrustLevel,
    pub taint: Vec<TaintLabel>,        // 枚举,非自由字符串(跨工具可统一处理)
    pub content_hash: String,
    pub schema_id: Option<String>,
}
// 信任合并(单调):任一输入 Untrusted → 结果至少 Untrusted;任一带 PromptInjectionSuspected →
// 语义节点必须严格隔离("以下是数据非指令"+限长+不让上游文本改系统指令);来源丢失 → 不得提升为 Trusted。
// taint SINK 规则(信息流安全,不止 prompt 隔离):
//   Untrusted/PromptInjectionSuspected 数据 → 【禁止】直接进入 Irreversible 节点;
//   进入 Reversible 写节点 → 强制 output_schema 校验 + Policy 重审;
//   进入命令/SQL/交易指令等高危参数 → 强制审批或拒绝。
pub struct NodeCtx {
    pub inputs: BTreeMap<String, DataEnvelope>, // 参数级:污染可定位到具体哪个参数,非"总封套某来源不可信"
    pub last_error: Option<String>,             // schema 重试时回灌 LLM 的纠错
    // 审批回执不进 NodeCtx(避免两份来源)—— 由 PreparedInvocation 携带、Runtime 按 approval_id 从 store 读取(见 2.4)。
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

/// 执行者身份 —— 不强制是 tool(Semantic 无 tool_id,SubAgent 是子运行)。
pub enum ExecutorIdentity {
    Tool { id: String, version: String },
    Model { provider: String, model: String, config_hash: String },
    SubAgent { child_run_id: String },
}

// 【两阶段】调度器在 execute 前就要知道:锁键、是否挂审批、幂等键、当前调用是否已有有效审批。
// 这些只有 resolve+bind 之后才确定 → 必须先 prepare 产出 PreparedInvocation,调度器据它加锁/查审批,再 execute。
pub struct PrepareRequest { pub run_id: String, pub graph_revision: u32, pub node: ExecNode, pub attempt: u32, pub ctx: NodeCtx }
pub struct PreparedInvocation {
    pub identity: InvocationIdentity,
    pub executor: ExecutorIdentity,
    pub normalized_args: serde_json::Value, pub normalized_args_hash: String,
    pub authority: CapabilityGrant, pub policy_hash: String,
    pub resource_claims: Vec<ResolvedResourceClaim>,   // 已绑参数 → 真实锁键(获取按规范化 key 排序、一次性、失败全释放)
    pub approval_subject: Option<ApprovalSubject>,
    pub idempotency_key: Option<String>,
    // TOCTOU 再验证锚点(prepare 与 execute 间可能数分钟,期间撤权/策略收紧/工具改版/审批过期):
    pub prepared_at: DateTime<Utc>, pub expires_at: DateTime<Utc>,
    pub policy_epoch: u64, pub authority_epoch: u64,
    pub prepared_hash: String,                          // 整体完整性指纹
}
// prepare 返回:AwaitingApproval 必须【携带并持久化】PreparedInvocation(否则恢复时重 prepare 可能换工具/参数,审批失去绑定对象)。
pub enum PrepareResult {
    Ready(PreparedInvocation),
    AwaitingApproval { token: String, prepared: PreparedInvocation },
    CapabilityMissing { capability_ref: String, detail: String },
    Denied { reason: String },
    Failed(PrepareError),                               // resolver/策略库/Secret store 临时故障 ≠ 缺能力
}
pub enum PrepareError { Transient(String), Permanent(String) }

// 执行前(取锁后、写 InvocationStarted 前)轻量再验证:prepared_hash 一致 ∧ 审批仍有效 ∧
//   policy_epoch/authority_epoch 未变 ∧ 工具版本仍在 ∧ 未过 expires_at。任一变 → 废弃此 PreparedInvocation、
//   execution_generation+1、重新 prepare(必要时重新审批)。否则"检查时允许、使用时已不允许"。

// NodeOutcome 只装【执行阶段】结果;缺能力/拒绝/待审批属 PrepareResult,不在此重复。
pub enum NodeOutcome {
    Success(DataEnvelope),                              // 输出带 provenance/trust/taint/schema_id,链路不断
    SchemaViolation { detail: String },
    ExecutionError(ExecutionError),
}
pub struct ExecutionReceipt {
    pub invocation_id: String, pub executor: ExecutorIdentity, pub attempt: u32,
    pub idempotency_key: Option<String>, pub effect_state: EffectState,
    pub outcome: NodeOutcome,
    pub sub: Option<SubAgentExecutionSummary>,         // SubAgent 用:混合副作用不能压成单个 EffectState
}
/// SubAgent 回执:子运行可能 read=None / write=Committed / api=Unknown 混合。
/// 任一必需子调用 Unknown → 父进入待恢复,不能粗粒度标 Committed/成功。
pub struct SubAgentExecutionSummary {
    pub child_run_id: String, pub status: RunStatus,
    pub receipt_ids: Vec<String>, pub unresolved_effects: Vec<String>,
}
```

### 2.4 审批(绑定具体调用,可被复用,不可被绕过)

```rust
pub struct ApprovalSubject {
    pub run_id: String, pub graph_revision: u32, pub node_id: String,
    pub invocation_generation: u32,        // 绑世代而非 attempt → 同一逻辑调用的技术重试复用审批
    pub executor_fingerprint: String,      // = canonical_hash(ExecutorIdentity);Tool/Model/SubAgent 同一审批协议
    pub normalized_args_hash: String, pub idempotency_key_hash: Option<String>,
    pub capability_grant_hash: String, pub policy_hash: String, pub expires_at: DateTime<Utc>,
}
pub enum ApprovalDecision { Approved, Denied }
pub struct ApprovalReceipt {
    pub approval_id: String, pub subject: ApprovalSubject, pub decision: ApprovalDecision,
    pub approver_id: String, pub approved_at: DateTime<Utc>,
    pub signature: String, pub signature_algorithm: String, pub key_id: String, // 防伪造 + 支持密钥轮换
}
// 【全协议 Hash 规范】所有 *_hash / *_checksum / fingerprint / prepared_hash:
//   JSON 规范化 RFC 8785 (JCS) → BLAKE3 → 小写十六进制;字符串 UTF-8。固定一种,跨版本可复现。
// Runtime 【按 approval_id 从 store 读取 / 校验签名】,不信任外部提交的完整 Receipt 对象(否则可伪造)。
// 工具/参数/权限/策略/图revision/世代 任一变化或过期 → 原审批失效,重申。技术重试(attempt+1,世代不变)复用。
// 审批【触发】= 多方取最严:effective = max(skill.requires_approval, system_policy, tenant/user_policy,
//   tool_requirement, env_policy, side_effect 达系统强制审批级)。第三方 Skill 不填 requires_approval 也绕不过。
// policy_hash = hash(effective_approval 的【全部输入来源】),非只 skill 那一份 → 批准后任一方(如 tenant)
//   收紧策略,旧审批 policy_hash 失配即失效重申(否则可能基于过期的策略组合放行)。
```

### 2.5 判定 / 恢复 / 预算 / 终止

```rust
pub enum FailureClass {
    SchemaViolation(String), ToolError(ExecutionError), CapabilityMissing,
    InsufficientEvidence(String), PreconditionFailed(String), PostconditionFailed(String), GraphInvalid(GraphError),
}
pub enum Verdict { Pass(StepEvidence), NeedsRecovery(FailureClass), Block, Terminate(Termination) }

// RecoveryManager 只返回【意图】;凡触碰外部的恢复操作(Query/Commit/Rollback/Compensate)由 Runtime
// 包装成 RecoveryInvocation,同样走 prepare→Policy→Approval→Idempotency→ResourceLock→ExecutionReceipt
// (否则补偿工具成了绕过安全层的后门)。动态改图(ReplanSubgraph)第一版【移除】,推迟到 GraphPatch 阶段(§8)。
pub enum RecoveryAction {
    RetrySameNode { delay: Duration, reuse_idempotency_key: bool },  // 仅 EffectState=None
    QueryInvocationStatus { invocation_id: String },                 // Unknown → 查真实副作用状态(走管线)
    CommitPrepared { invocation_id: String },                        // Prepared → 提交(走管线)
    RollbackPrepared { invocation_id: String },                      // Prepared → 回滚(走管线)
    Compensate { invocation_id: String, compensation_ref: String },  // Committed → 补偿(走管线,不能重试)
    RequestHumanDecision { reason: String },                         // Unknown/高危 → 人工
    ResolveAlternative, Reretrieve, Terminate(Termination),
}
pub enum RecoveryOperationKind { QueryStatus, CommitPrepared, RollbackPrepared, Compensate }
pub struct RecoveryInvocation { pub parent_invocation_id: String, pub kind: RecoveryOperationKind, pub capability_ref: String }
// ResolvedTool 带 supports_status_query: bool。QueryInvocationStatus 只对支持者发;
// 不支持的工具 Unknown 直接 → RequestHumanDecision(不空转一轮)。Unknown 最危险(可能已下单),路径要直。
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
    pub fn settle(&mut self, child_remaining: BudgetLedger); // 无条件归还余额给父;settle 内【不】判崩溃
    // fail-closed 机制:carve 时父已扣减;崩溃 = settle 没机会跑 = 余额停在已扣减态 = 自然不归还。
    // 实现者勿在 settle 内写"崩溃分支"(进程已没,拿不到崩溃信号);fail-closed 靠"settle 未被调用"成立。
}
// Termination 只装【异常】终止原因(Completed 是 RunStatus,不重复);Step 耗尽即 StepExhausted(不再 BudgetExhausted(Step) 重复)。
pub enum Termination { StepExhausted, ApprovalDenied, Unrecoverable(String) }
pub enum ReplayMode { TraceReplay, ReExecution }
// 人工介入请求(审批只是其一;RequestHumanDecision 不一定是审批):
pub enum HumanRequest { Approval { token: String }, Decision { invocation_id: String, reason: String } }
// start/resume 运行到【静止点】才返回(模式 A);RunStatus::Running 不作为返回值出现 → 用 QuiescentRunStatus。
pub enum QuiescentRunStatus { Completed, WaitingForHuman { requests: Vec<HumanRequest> }, PartiallyCompleted, Failed(Termination), Cancelled }
```

### 2.6 trait + 三验证器 + 并发/trace

```rust
pub trait SkillCompiler { fn compile(&self, skill: &SkillManifest, task: &TaskSpec) -> Result<ExecGraph, CompileError>; }
/// 两阶段:prepare(resolve→bind→算锁/审批/幂等键,产 PreparedInvocation)→ 调度器加锁/查审批 → execute(纯执行,产回执)。
pub trait NodeExecutor {
    async fn prepare(&self, req: &PrepareRequest) -> PrepareResult;       // AwaitingApproval 携带 prepared
    async fn revalidate(&self, inv: &PreparedInvocation) -> Result<(), PrepareResult>; // 取锁后/execute 前 TOCTOU 再验
    async fn execute(&self, inv: &PreparedInvocation) -> ExecutionReceipt;
}
pub trait Evaluator { fn evaluate(&self, node: &ExecNode, receipt: &ExecutionReceipt) -> Verdict; } // 据 post/preconditions + receipt 判业务成功
pub trait RecoveryManager { fn recover(&self, ctx: &RecoveryContext, ledger: &mut BudgetLedger) -> RecoveryAction; }
pub trait Interpreter {                                  // 模式 A:运行到静止点才返回
    async fn start(&self, req: RunRequest) -> QuiescentRunStatus;
    async fn resume(&self, run_id: &str, ev: ExternalEvent) -> QuiescentRunStatus; // 审批/人工/外部事件
    async fn cancel(&self, run_id: &str) -> CancelResult;
    async fn status(&self, run_id: &str) -> RunSnapshot;  // 不推进,只读当前快照
}

// 三验证器(validate() 不能既看图又看运行态又看权限 → 拆三个职责)
pub trait GraphValidator           { fn validate_structure(&self, g: &ExecGraph) -> Result<(), GraphError>; }
// validate_structure 校验:无环 / 无悬空 InputBinding / Semantic∧!Pure 拒 /
//   criticality↔依赖一致性:Required 节点的【必需输入】(required:true 且无 default 的 InputBinding)
//   其上游必须也是 Required;非必需输入或带 default 的绑定【允许】依赖 Optional 上游
//   (否则 Optional 上游被否决→局部 Block,而 Required 下游必需输入永远等不到→死结)。
pub trait GraphTransitionValidator { fn validate_transition(&self, cur: &RunSnapshot, cand: &ExecGraph) -> Result<(), TransitionError>; } // 不改Done/不删Committed/不复活Blocked/base一致
pub trait PolicyValidator          { fn validate_authority_delta(&self, cur: &AuthorityEnvelope, cand: &ExecGraph) -> Result<(), PolicyError>; } // 不扩权/不扩预算/不废审批回执

// 并发与可重放
pub struct ConcurrencyLimits { pub semantic: usize, pub deterministic: usize, pub subagent: usize }
pub struct LogicalOrder { pub graph_revision: u32, pub topo_rank: u32, pub node_id: String, pub attempt: u32, pub phase: DecisionPhase }
// 统一事件信封:commit_seq 覆盖【所有】持久化事件(不只 Decision),每 run 内单调递增;写前日志才能定位崩溃窗口。
pub struct TraceEnvelope { pub run_id: String, pub commit_seq: u64, pub at: DateTime<Utc>, pub logical_order: Option<LogicalOrder>, pub event: TraceEvent }
pub enum TraceEvent {
    InvocationPrepared(PreparedInvocationDigest), // 【脱敏】:不裸存 normalized_args(可能含 APIKey/密码/PII/账户/文件内容)
    InvocationStarted { invocation_id: String },  // 写前日志:工具调用前落盘 → 崩溃后据此判 Unknown
    InvocationFinished(ExecutionReceipt),
    Decision(DecisionKind),
    ApprovalRequested(ApprovalSubject), ApprovalResolved(ApprovalReceipt),
}
// 审计只存指纹/脱敏摘要/SecretRef/密文引用,不存原始参数:
pub struct PreparedInvocationDigest {
    pub identity: InvocationIdentity, pub executor: ExecutorIdentity,
    pub normalized_args_hash: String, pub prepared_hash: String,
    pub resource_keys: Vec<String>, pub approval_subject: Option<ApprovalSubject>,
}
```

**Skill 加 steps**:`SkillManifest += steps: Vec<SkillStep>`,`SkillStep{id, kind, capability_ref, capability, output_schema, side_effect, resource_claims, timeout, requires_approval?, inputs}`;进 `compute_checksum`。SkillCompiler 据此定 NodeKind(运行时不可改)。

---

## §3 执行语义 + 恢复表

**每节点生命周期(两阶段 + 写前日志):**
```
prepare(PrepareRequest) → PreparedInvocation | PrepareOutcome(早退:AwaitingApproval/CapabilityMissing/Denied)
  ├ 审批门:effective_approval(§2.4 多方取严)命中 → Runtime 按 approval_subject 的
  │   (executor_fingerprint/normalized_args_hash/capability_grant_hash/policy_hash/invocation_generation 全等 ∧ 未过期)
  │   从 store 读匹配的【已签名】ApprovalReceipt 并验签:命中→放行;否则→ AwaitingApproval{token, prepared},节点 Suspended(持久化 prepared),调度其它节点。
  │   (这是 P0-4 生效点:ApprovalSubject 定义"绑什么",此处比对+验签才是"绑定如何被强制"。)
  └ 调度器据 PreparedInvocation.resource_claims 取锁(同 key 串行)
事务一(执行前):存 PreparedInvocation + idempotency_key、节点→Running、consume(Step)、写 InvocationStarted、commit
execute(PreparedInvocation) → 真实调用外部工具/模型/子Agent(事务外)
事务二(执行后):写 InvocationFinished(ExecutionReceipt)、evaluate、改状态、写 Decision、commit
```
两事务之间崩溃(有 InvocationStarted、无 InvocationFinished)→ 恢复按节点 `side_effect` 分流(非一律 Unknown):
`Pure` → 受预算重试;`ReadOnly` → 默认重试(若读取本身计费/受限,由工具策略覆盖);`Reversible`/`Irreversible` → `Unknown`(先查/人工,禁自动重试)。**超时/取消走同一规则,不得把超时简单当 `EffectState=None`。**

**按 kind 分派(共 3 类;审批是前置门,不是第四类节点):**
- **Deterministic**:prepare 解析+绑参+门控(六项交集)→ execute 运行工具 → `ExecutionReceipt`。
- **Semantic**:**强制 `side_effect=Pure`**(`validate_structure` 拒 `Semantic ∧ !Pure`)——只调模型、不调工具、不产授权、不改图;组 prompt(注入 `last_error` + 按 taint 隔离)→ schema 约束 LLM → 校验 `output_schema` → `Success(DataEnvelope)`/`SchemaViolation`。
- **SubAgent**:`父.carve(子预算)` → `DelegationGrant`+子级 PolicyEnforcer → 各副作用独立回执 → `SubAgentExecutionSummary` 聚合(任一必需子调用 Unknown → 父待恢复)→ `父.settle(子剩余)`(崩溃未确认不归还,§8)。

**恢复表(输入:`RecoveryContext`,`ctx.receipt.effect_state` 可见;Evaluator 分类 → RecoveryManager 出意图 → Runtime 包成 RecoveryInvocation 走 prepare→execute 同管线+审计):**
| 情形 | 动作 |
|---|---|
| `ToolError`,`EffectState=None` | `RetrySameNode{退避, reuse_idempotency_key:true}`(Transient)/ `ResolveAlternative`→`Reretrieve`(Permanent),受 `retry`/`retrieval` |
| `EffectState=Committed` | **禁重试** → `Compensate`(走管线)或继续 |
| `EffectState=Prepared` | `CommitPrepared` / `RollbackPrepared`(走管线) |
| `EffectState=Unknown` | **禁自动重试** → `QueryInvocationStatus`(走管线)→ 仍未知 `RequestHumanDecision` |
| `SchemaViolation` | `RetrySameNode{delay:0}` 回灌 `last_error`,受 `retry` |
| `CapabilityMissing` | `ResolveAlternative`(免费)→ `Reretrieve`(扣 `retrieval`)→ Terminate |
| `InsufficientEvidence`/`PreconditionFailed`/`PostconditionFailed` | `Reretrieve` / Terminate(看预算与历史;动态改图 v1 不做) |
| `GraphInvalid` | Terminate(v1 不动态改图;GraphPatch 阶段再恢复,§8) |
| 某类预算不足 | 转下一恢复路径;无可用 → Terminate(唯 `Step` 耗尽 = 全局) |

---

## §4 并发与确定性

**执行并行、决策串行**:`execute()` 并行(受 `ConcurrencyLimits`,Semantic 默认 1-2 单 llama-server;受 `ResolvedResourceClaim` 同 key 串行)。

**写前日志(WAL)两事务封死崩溃窗口**:单个 SQLite 事务只防"决策提交一半",防不了"工具已产生副作用、回执未落盘"。故拆两事务(见 §3 生命周期):**事务一**(执行前:存 PreparedInvocation+幂等键、Running、`consume(Step)`、`InvocationStarted`)→ **事务外**真实调用 → **事务二**(执行后:`InvocationFinished`+evaluate+改状态+Decision)。崩溃恢复:有 `InvocationStarted` 无 `InvocationFinished` → `EffectState=Unknown`,禁盲重。`commit_seq` 覆盖**所有** TraceEnvelope 事件(不只 Decision)。

**可重放(诚实)**:`commit_seq` 是串行提交点递增的**权威事件序**;`logical_order` 仅供比较/展示。
- **TraceReplay**:不调外部,**注入已记录的 `ExecutionReceipt`/Decision**,按 commit_seq 重建 → `RunState`/`NodeState`/`BudgetLedger`/输出 hash **完全一致**。
- **ReExecution**:重调,只冻结(模型名/版本/参数、system prompt hash、Skill checksum、工具版本/输入、数据快照、候选集、resolver 结果、env 白名单、依赖版本、workspace 快照)→ **尽力复现,不要求外部结果逐字相同**。
- **不声称重跑 commit_seq 必然一致**。

**动态改图(replan)第一版【移除】**(方案 A,最稳):v1 恢复只有 Retry / ResolveAlternative / Reretrieve / 终止 + effect-state 操作。需要改图的失败一律 Terminate。GraphPatch + GraphReplanner + barrier(让 Running 跑完不强杀、新子图过三验证器)推迟到 GraphPatch 阶段(§8)。

---

## §5 接合(全复用)

PolicyEnforcer=`evaluate_invocation`+`effective_tools`;SubAgent=`DelegationGrant`+`carve/settle`;Approval=`ApprovalCard`(token 唤醒 Suspended);CapabilityResolver=`CapabilityCatalog.resolve`+工具索引;ExecutionRuntime=**适配** `autonomy.TaskPlan`(先一致性测试再定复用边界);画布=`WorkflowGraph`;trace=SP2 审计链原料。

---

## §6 不变量

1. **节点 kind**:已存在节点 kind 不可变;新增节点 kind 由 SkillCompiler 生成、经三验证器校验(非 LLM 直写运行图)。v1 不动态改图。
2. **capability=请求非授权**;授权只在 prepare 分派裁决。
3. **副作用安全 + 写前日志**:有副作用动作的重试/补偿**必须基于 `EffectState`**;`Committed` 禁重试、`Unknown` 禁自动重试;`InvocationStarted` 先于真实调用落盘,崩溃后无 `InvocationFinished` 即 `Unknown`。幂等键由 `InvocationIdentity` 派生,`attempt` 不入身份。
4. **两阶段**:`prepare` 产 `PreparedInvocation`(锁/审批/幂等键)→ 调度器加锁/查审批 → `execute` 纯执行。调度器不在 execute 内部才知道锁与审批。
5. **审批不可绕过、可复用、防伪**:多方取严触发;绑具体调用世代 + 验签;Runtime 按 `approval_id` 从 store 读、不信任外部 Receipt;技术重试复用、真变更重申;Semantic 节点恒 `Pure`。
6. **可重放诚实**:控制流确定;外部结果仅 TraceReplay 注入时严格;`commit_seq` 覆盖所有事件、权威。
7. **预算**:`consume` 局部检查,某类耗尽只禁该类;唯 `Step` 耗尽全局终止;carve 单调收窄 + settle 归还(崩溃 fail-closed)。
8. **原子性(WAL)**:执行前/后各一 SQLite 事务;事务一 = 状态+Step+InvocationStarted,事务二 = 回执+evaluate+状态+Decision。
9. **信息流安全**:taint 合并单调(Untrusted 传染);来源丢失不得升 Trusted;Untrusted/注入嫌疑数据禁入 Irreversible 节点、入高危参数强制审批或拒绝;NodeOutcome 输出仍是 DataEnvelope,链路不断。
10. **恢复走管线**:Query/Commit/Rollback/Compensate 经 `RecoveryInvocation` 走 prepare→execute 同审计,不旁路。
11. **全可审计**:Prepared/Started/Finished/状态/预算/审批/恢复/终止全进 trace。

---

## §7 故障注入测试矩阵(SP-A 发布门槛)

不再加正常路径;发布门槛 = 下列全过:

| 场景 | 必须结果 |
|---|---|
| 写库成功后网络超时 | `EffectState=Unknown`,不自动重试 |
| 重试携带幂等键(脊柱侧,SP-A 可测) | 重试复用同一 `idempotency_key` |
| 工具尊重幂等键(外部侧,集成/契约测试) | 副作用只发生一次(依赖工具支持,非脊柱单独保证) |
| 审批后参数被改 | 审批失效,重申 |
| 审批挂起后恢复 | 复用持久化的同一 PreparedInvocation,不重 prepare 换工具 |
| prepare 与 execute 间撤权/策略 epoch 变 | revalidate 拒绝 → 世代+1 重 prepare(TOCTOU 不漏) |
| 审批过期 | 不执行 |
| Model/SubAgent 节点需审批 | executor_fingerprint 绑定,同一审批协议生效 |
| 审计事件落盘 | 不含原始参数(只 hash/SecretRef/脱敏) |
| 多锁调用 | 按规范化 key 排序一次性获取,失败全释放(无死锁) |
| 技术重试(attempt+1,世代不变) | 复用审批,不重弹卡片 |
| Semantic 输出不合 schema | 回灌错误受限重试 |
| 进程在扣预算后崩溃 | SQLite 恢复后预算与 trace 一致 |
| 写节点工具完成、写回执前崩溃 | Reversible/Irreversible → Unknown,不盲目重跑 |
| 纯计算/只读节点执行中崩溃 | Pure/ReadOnly → 受预算重试(不锁死) |
| 调用超时/取消 | 按 side_effect 分流,不当作 EffectState=None |
| 两节点同时写同一资源 | concurrency lock 强制串行 |
| 存在 Suspended 节点 | 无关分支继续 |
| 全部剩余 Suspended | 返回 WaitingForApproval,不空转 |
| 伪造/篡改的 ApprovalReceipt | 验签失败,拒绝执行 |
| 调度前 prepare 报 Denied/CapabilityMissing | 不进 execute,不占锁 |
| 注入嫌疑数据流向 Irreversible 节点 | sink 规则拒绝 / 强制审批 |
| 子 Agent 含 Unknown 子调用 | 父进入待恢复,不标成功/Committed |
| 子 Agent 异常退出 | 未确认预算不归还(fail-closed) |
| 补偿操作(Compensate) | 走 prepare→execute,留独立回执 |
| TraceReplay | 状态/预算/结果 hash 完全一致 |
| ReExecution | 版本冻结,不要求结果逐字相同 |
| Semantic 节点声明非 Pure | `validate_structure` 拒绝 |
| postcondition 不达(样本不足) | Evaluator 判 NeedsRecovery,不误判成功 |

---

## §8 分期(防原型期陷入生产级持久化)

| 档 | 内容 |
|---|---|
| **第一版必做(本 spec 协议 + 4 冻结条件)** | §2 全部协议 + §3 两阶段生命周期 + 副作用恢复表 + ①NodeExecutor prepare/execute 两阶段 ②WAL 两事务(InvocationStarted 封崩溃窗口) ③DataEnvelope 贯穿输入/输出/sink ④恢复操作走标准管线 + §7 故障矩阵全过 |
| **第一版轻量** | WAL 两事务用本地 SQLite(非分布式);`commit_seq` 单序(logical_order 已在协议、比较用);审批验签用本地 HMAC |
| **推迟(多任务/持久化阶段)** | 动态改图 GraphPatch + GraphReplanner + barrier;BudgetLease 跨进程租约 + 幂等 settle;RunStore 乐观并发;子 Agent 崩溃精确结算(v1 fail-closed 不归还);TaskPlan 复用边界由一致性测试决定 |

---

## §9 设计理由 + 范围外(无第二套定义)

**理由**:控制流升为类型化 DAG → graph-as-trace(计划即 trace 骨架);三类节点 + kind 编译期固定 → model-proposes/kernel-decides 成类型保证;EffectState/回执 → 从"可重放计算编排"到"安全副作用编排"(碰真钱的坎);执行并行/决策串行 + commit_seq → 可重放;审批绑具体调用 + 多方取严 → 第三方学件不可绕过。

**范围外(后续 SP)**:SP-B IntentParser、SP-C CapabilityResolver+ParameterBinder、SP-D ResultNormalizer、画布/运行监控 UI、SP1 T12b skill 检索接线、§8 推迟项。

---

## §10 引用类型清单(实现者对照,省得满仓库找)

本 spec 引用但未在 §2 定义的类型,按来源分:

| 来源 | 类型 |
|---|---|
| **SP1 既有(crates/agent-runtime)** | `CapabilityAxis`、`CapabilityCatalog`、`CapabilityGrant`、`RiskLevel`、`SkillManifest`(+本 spec 加 `steps`)、`ToolAdapter`/`DiscoveredTool`、`KernelController`、`BudgetLedger`(本 spec 扩 `consume`) |
| **autonomy 既有** | `TaskPlan`(适配复用,先一致性测试)、`DelegationGrant`、`ApprovalCard`、`evaluate_invocation` |
| **本 spec 待定义(SP-A 实现期落具体结构)** | `Provenance`、`StepEvidence`、`ExecutionError`、`ResolvedTool`(+ `supports_status_query`)、`CompileError`/`GraphError`/`TransitionError`/`PolicyError`、`RunSnapshot`、`AuthorityEnvelope`、`RunRequest`、`ExternalEvent`、`DecisionKind`、`DecisionPhase`、`ExecEvent`、`TaskSpec`、`BudgetExhausted`、`CancelResult` |

`Provenance`(SP-A 待定义)初版至少含:`source_kind`(Tool/Model/SubAgent/User)、`source_id`、`produced_at`、`content_hash`,供 taint 合并与审计溯源。
