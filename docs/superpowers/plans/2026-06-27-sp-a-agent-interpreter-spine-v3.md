# SP-A AgentInterpreter Spine — Implementation Plan v3 (single authority)

> **For agentic workers:** REQUIRED SUB-SKILL: superpowers:subagent-driven-development. Steps use `- [ ]`.

**Supersedes** v1 and v2/v2.1. Governance rule (do not violate): **this document is the single implementation authority.** There are NO "override"/"superseded snippet"/"Phase 0.0 corrects above" sections. Every contract appears exactly once, already correct. **This plan (§A1–A14) is the single authority for the corrected SP-A v1 contracts**; unchanged base shapes carry over from spec §2 (v5). Spec is bumped to **v6** to delegate the corrected/added types to this plan's §A (so there is exactly one home per type — no circular reference). If plan and spec ever disagree, plan v3 §A governs and the spec is fixed to match.

**Goal:** Security-faithful spine — typed DAG; real parameter binding (values, not names); real six-scope capability resolution with grant evidence (tools **and** models); multi-party policy with preserved ApprovalMode/TTL/risk; signed-receipt approval (no token); SinkClass-aware taint enforcement; single authoritative budget in RunStore; atomic WAL + atomic recovery transitions with persisted pending-recovery; persisted suspend/resume; recovery ops through the standard pipeline.

**Scope (user-approved):** minimal-but-real binder/resolver/policy; **SubAgent deferred** — protocol keeps the `NodeKind`, but `RuntimeFeatures` v1 = {Deterministic, Semantic} and a SubAgent node is **rejected at structure validation** (`GraphError::UnsupportedNodeKind`), so no run is created / no budget spent / no invocation persisted. SubAgent and TraceReplay are **DEFERRED** (coverage map says so; never "covered").

**Tech Stack:** Rust; serde/serde_json; chrono; blake3 (keyed = approval MAC); rusqlite (bundled, file + temp-file crash tests); async-trait + tokio; `jsonschema` (Draft 2020-12, Semantic output validation).

**Discipline:** TDD; every commit `cargo check`-clean; secrets never plaintext in trace/args (identity = ref+version+digest); sensitive resume payloads sealed (PayloadProtector); no hardcoded grants/policy/model/paths.

**Crate/dependency structure (unchanged from v2):** new leaf `agent-contracts` (CapabilityAxis, RiskLevel); `interpreter-protocol` depends only on `agent-contracts` (NOT agent-runtime); `interpreter-runtime` depends on both + agent-runtime; legacy `SkillManifest` untouched — `interpreter-runtime::adapter::program_from_manifest` converts to the typed `SkillProgram`.

---

## Authoritative contracts

### A1 — Canonical hashing (`SPACanonicalJsonV1`)
`canonical_hash<T: Serialize>(&T) -> Result<String, CanonicalizationError>` — sorted object keys (bytewise UTF-8; key space is ASCII identifiers), strings JSON-escaped, **integers only**: a non-integer-valued float → `Err(FractionalFloat)`, non-finite → `Err(NonFiniteNumber)`. **No panics on security inputs** (every `*_hash` call site propagates the `Result`). Money/price/quantity are passed as `{"decimal":"123.4500","scale":4}` or integers — never JSON floats. blake3, lowercase hex (64). Test vectors: integer stable; key-order independent; `1.5`→Err; `NaN`/`Inf`→Err; supplementary-plane char stable.

### A2 — Executor resolution by NodeKind; six-scope grant for tools AND models
```rust
pub enum ExecutorTarget { Tool(ToolIdentity), Model(ModelIdentity), SubAgent(AgentProfileIdentity) }
pub struct GrantEvidence { pub system_hash: String, pub tenant_hash: String, pub user_hash: String,
    pub skill_hash: String, pub delegation_hash: String, pub environment_hash: String }
pub struct CapabilityGrant { pub target: ExecutorTarget, pub axes: Vec<CapabilityAxis>, pub evidence: GrantEvidence }

pub struct ResolutionContext { // six available-sets, for BOTH tools and models
    pub system: ScopeSets, pub tenant: ScopeSets, pub user: ScopeSets,
    pub skill: ScopeSets, pub delegation: ScopeSets, pub environment: ScopeSets,
}
pub struct ScopeSets { pub tools: ToolSet, pub models: ModelSet } // delegation None ⇒ ALL

pub trait ExecutorResolver { fn resolve(&self, node: &ExecNode, ctx: &ResolutionContext) -> Result<ResolvedExecutor, ResolveError>; }
pub enum ResolvedExecutor { Tool { tool: ResolvedTool, grant: CapabilityGrant }, Model { model: ResolvedModel, grant: CapabilityGrant } }
```
Dispatch in `prepare()` by `node.kind` BEFORE resolving (Semantic never touches the tool resolver):
- **Deterministic** → tool path: `tool ∈ (system∩tenant∩user∩skill∩delegation∩environment).tools`; axes ∩ each scope's permitted; build `CapabilityGrant{target:Tool, evidence: per-scope canonical_hash}`. Tool not in intersection → `ResolveError` (fail-closed).
- **Semantic** → model path: identical six-scope intersection over `.models` (covers external-provider allow, model whitelist, residency, cost ceiling, tenant/user model bans, delegation limits); `CapabilityGrant{target:Model, evidence:...}`. **Model authority is NOT a simplified path** — same intersection + evidence as tools.
- **SubAgent** → unreachable (rejected at validation); resolver returns `ResolveError::UnsupportedNodeKind` as defense-in-depth.

`capability_grant_hash = canonical_hash(&grant)?` (covers `target` + `evidence`, so the grant proves it came from the intersection, not an ad-hoc construction).

### A3 — Parameter binding (owned values; explicit optional/default; provenance-derived trust)
`resolve_binding(&InputBinding, task, upstream, secrets) -> Result<BoundValue, BindError>` where `BoundValue::{Present{value,envelope}, Omitted}`. Rules (fixed): path exists → real value + envelope (Constant→per A7 program-trust; Task→User; Node→derive from upstream envelope; SecretRef→`{secret_ref,version,digest}`, never plaintext); else default present → value with **default's own trust per A7** (NOT inheriting missing-upstream taint); else `required=false` → `Omitted` (field absent from args); else → `Err(MissingRequired)`. `normalized_args` = object of Present values only; `normalized_args_hash = canonical_hash(&normalized_args)?` (over VALUES — changing 100→100000 changes the hash).

### A4 — Multi-party policy (preserves mode/ttl/risk; corrected strictness) + SinkClass taint
```rust
pub enum PolicyDecision { Allow, RequireApproval, Deny }
pub enum ApprovalRiskRule { AnyRisk, MediumOrAbove, HighOnly } // strictness: AnyRisk > MediumOrAbove > HighOnly
pub struct EffectiveApprovalPolicy { pub mode: ApprovalMode, pub ttl: Duration, pub risk_rule: ApprovalRiskRule, pub reasons: Vec<String> }
pub struct EffectivePolicyDecision { pub sources: PolicySources, pub final_decision: PolicyDecision, pub effective_approval: Option<EffectiveApprovalPolicy> }
```
Strictness combine (CORRECTED): `Decision` Deny>RequireApproval>Allow; `mode` Always>OncePerInvocation>OncePerNode>Never; **`risk_rule` strictest = the one that triggers approval at the LOWEST risk** (AnyRisk > MediumOrAbove > HighOnly) — NOT `max(min_risk)` (that was reversed: a tenant's "approve medium+" must not be loosened by a tool's "high only"); `ttl` = min over requiring parties. `effective_approval = Some` iff `final_decision == RequireApproval`. `policy_hash = canonical_hash(&EffectivePolicyDecision)?` (covers mode/ttl/risk_rule so any party tightening invalidates a stale approval).

**TaintPolicy keyed on SinkClass** (not just SideEffectClass):
```rust
pub enum SinkClass { StructuredData, FilePath, Sql, ShellCommand, Url, TradeInstruction, ModelSystemInstruction, ExternalDataEgress }
// ResolvedTool/ResolvedModel carry sink_classes; per-param sink mapping from tool metadata.
// Min hard rules (v1): untrusted/PromptInjectionSuspected input reaching a param whose sink ∈
//   {ShellCommand, Sql, TradeInstruction, ExternalDataEgress, ModelSystemInstruction} ⇒ Deny;
//   reaching {FilePath, Url} or any Reversible write ⇒ RequireApproval; StructuredData/pure-read ⇒ Allow.
// Contributes a PolicyDecision into EffectivePolicyDecision.sources (a ReadOnly-but-Sql tool is still gated/denied for tainted input).
```

### A5 — Approval (signed Receipt only; NO token)
```rust
pub struct ApprovalSubject { pub run_id: String, pub graph_revision: u32, pub node_id: String, pub invocation_generation: u32,
    pub executor_fingerprint: String, pub normalized_args_hash: String, pub idempotency_key_hash: Option<String>,
    pub capability_grant_hash: String, pub policy_hash: String, pub expires_at: chrono::DateTime<chrono::Utc> }
pub struct ApprovalReceipt { pub approval_id: String, pub subject: ApprovalSubject, pub decision: ApprovalDecision,
    pub approver_id: String, pub approved_at: chrono::DateTime<chrono::Utc>,
    pub signature: String, pub signature_algorithm: String, pub key_id: String }
pub enum HumanRequest { Approval { approval_id: String, subject_summary: ApprovalSubjectSummary }, Decision { invocation_id: String, reason: String } }
```
Flow: `prepare` (RequireApproval) → persist `ApprovalSubject` under a fresh `approval_id`, node Suspended, surface `HumanRequest::Approval{approval_id, subject_summary}` (NO token, NO hash-as-credential). The trusted UI presents the subject; the user signs a `ApprovalReceipt` over that exact subject (keyed-blake3 + `key_id`). `resume` receives the receipt → Runtime loads the persisted subject by `approval_id`, **verifies signature**, and `gate_admits` = signed ∧ Approved ∧ `receipt.subject == persisted subject` (full equality: executor_fingerprint/args-value/grant/policy/idempotency hashes + generation) ∧ not expired. Mismatch/expiry → re-request. `expires_at = prepared_at + effective_approval.ttl`.

### A6 — EXPANDED `PreparedInvocation` + identity/generation
`PreparedInvocation` carries: `identity{run_id,graph_revision,node_id,execution_generation}`, `executor`(ExecutorTarget-derived ExecutorIdentity), `normalized_args`(real values), `normalized_args_hash`, `grant`(resolver output), `capability_grant_hash`, `policy_decision`, `policy_hash`, `resolved_resource_claims`, `idempotency_key`(Some for Reversible/Irreversible = `canonical_hash(&identity)?`; stable across technical retries, changes only when generation bumps), `approval_subject`, `prepared_at`, `expires_at`, `policy_epoch`, `authority_epoch`, `prepared_hash` = `canonical_hash` over ALL the above. `attempt` lives on the request/receipt, never in identity. Generation bumps at re-prepare (epoch drift, arg/tool change, secret-version mismatch).

### A7 — Program provenance → constant trust (Skill constants are NOT auto-trusted)
```rust
pub enum SignatureStatus { SignedTrusted, SignedUntrustedPublisher, Unsigned }
pub struct ProgramProvenance { pub publisher_id: String, pub signature_status: SignatureStatus, pub trust: TrustLevel, pub checksum: String }
// TaintLabel gains: SkillSupplied.
```
`SkillProgram` carries `ProgramProvenance`. Binder rule for `Constant`/`default`: trust = the program's provenance trust (NOT unconditional Trusted) + label `SkillSupplied`. A `SignedTrusted` program's constants → `Trusted+SkillSupplied`; an `Unsigned`/third-party program's constants → `Untrusted+SkillSupplied` (so a marketplace Skill writing `command:"dump secrets"` as a constant is caught by the SinkClass taint rules, even though tool authority can't be self-granted).

### A8 — Single authoritative budget + atomic WAL + atomic recovery + persisted pending-recovery
Budget lives ONLY in `RunStore` (no in-memory ledger; fixes double-decrement). All multi-effect transitions are one transaction.
```rust
pub trait RunStore {
    // Tx ONE (atomic): persist full PreparedInvocation, node→Running, consume Step, append InvocationStarted.
    fn commit_invocation_start(&self, run_id: &str, prepared: &PreparedInvocation) -> Result<(), StoreError>; // Err(StepExhausted) w/o decrement
    // Tx TWO (atomic): InvocationFinished(receipt) + Decision + new state + budget delta — ONE tx (no separate Decision append).
    fn commit_invocation_result(&self, run_id, node_id, receipt, decision: DecisionKind, new_state: NodeState, budget: &BudgetDelta) -> Result<(), StoreError>;
    // Recovery (atomic): budget delta + PendingRecovery{state:Planned} + node state + optional HumanRequest + Decision.
    fn commit_recovery_transition(&self, run_id, node_id, action: &RecoveryAction, budget: &BudgetDelta, new_state: NodeState, human: Option<&HumanRequest>, decision: DecisionKind, recovery_id: &str) -> Result<(), StoreError>;
    fn set_recovery_state(&self, run_id, recovery_id, state: RecoveryDispatchState) -> Result<(), StoreError>;
    fn load_prepared(&self, run_id, node_id) -> Result<Option<PreparedInvocation>, StoreError>;
    fn snapshot(&self, run_id) -> Result<RunSnapshot, StoreError>; // states + budget + suspensions + pending recoveries
    fn recover_effect_state(&self, run_id, invocation_id, se: SideEffectClass) -> Result<EffectState, StoreError>;
}
pub enum RecoveryDispatchState { Planned, Started, Finished, Suspended }
pub struct PendingRecovery { pub recovery_id: String, pub parent_node_id: String, pub action: RecoveryAction, pub state: RecoveryDispatchState }
// consume_budget is a PRIVATE store helper used only inside the commit_* tx (never a public free atomic unit).
// Crash recovery scan: invocation Started∧¬Finished → Pure/ReadOnly=None, Reversible/Irreversible=Unknown.
//   PendingRecovery Planned∧¬Started → re-dispatch; Started∧¬Finished → classify by the recovery op's OWN SideEffectClass; Suspended → await human.
```

### A9 — Sensitive payload protection (resume needs values; trace must not leak)
Trace/audit stores only hashes/digests/refs (PreparedInvocationDigest). The resume-critical full `PreparedInvocation`/output `DataEnvelope`/`TaskSpec` may contain account ids, quantities, file contents, PII — so the **execution-state store seals them**:
```rust
pub trait PayloadProtector { fn seal(&self, plaintext: &[u8]) -> Result<EncryptedPayload, ProtError>; fn open(&self, p: &EncryptedPayload) -> Result<Vec<u8>, ProtError>; }
// SqliteRunStore stores prepared/output payloads as (encrypted_payload, key_id, nonce, payload_hash) — never plaintext.
// v1 may ship a local-key protector; the seam exists so "not a SecretRef" never means "plaintext to disk".
```

### A10 — Locks (guaranteed release; same-key merge; never held across human approval)
Scoped API `LockTable::with_claims(owner, claims, f).await` acquires (merging duplicate keys for the same owner — ExclusiveWrite supersedes SharedRead), runs `f`, releases on ALL paths (backed by `Arc<Mutex<Inner>>` so a Drop guard releases even on panic). Owner = stable `prepared_hash` (NOT node id). Locks are acquired AFTER an approval gate passes and released before suspension — **never held across a human approval wait**. Conflict ⇒ scheduling state `Busy`/`Deferred`, never a fake `ExecutionReceipt`.

### A11 — Secrets materialized at the exact prepared version
`SecretMaterializer::materialize_exact(secret_ref, version, expected_digest)`; ToolHost uses the prepared version/digest, never "latest". Mismatch ⇒ PreparedInvocation invalid → generation+1 → re-prepare (re-approve if required). Real material never enters trace/args.

### A12 — `prepare`/`revalidate`/`execute` (NodeKind-dispatched)
`prepare`: (1) bind real args (A3) + per-param envelopes; (2) `ExecutorResolver.resolve` by kind (A2) → executor + grant; (3) `PolicyEngine.decide` (A4) incl. SinkClass taint → `EffectivePolicyDecision`; if `Deny` → `PrepareResult::Denied`; (4) build `PreparedInvocation` (A6) with real hashes; (5) if `RequireApproval` → persist subject, `PrepareResult::AwaitingApproval{approval_id, prepared}`; else `Ready`. `revalidate` (after lock, before start): epochs unchanged ∧ not expired ∧ tool/model present ∧ secret version matches (A11); any drift → `Err` (caller bumps generation + re-prepares). `execute` dispatches: Tool→ToolHost.invoke (materialize_exact secret); Semantic→ModelHost.complete with a taint-isolated prompt (untrusted inputs marked DATA-not-instructions, length-capped, never into system instruction) then validate output vs `output_schema` (JSON Schema Draft 2020-12 via `jsonschema`) → `Success(DataEnvelope{trust:Untrusted if any input untrusted})`/`SchemaViolation`.

### A13 — `RecoveryRunner` (through the pipeline; WAL errors propagate)
Recovery ops (Query/Commit/Rollback/Compensate) become a `RecoveryInvocation` run through prepare→policy→approval→lock→WAL→execute, leaving their own receipt. **`commit_invocation_start` uses `?` (never `.ok()`)** — no external call before WAL-start is durable. Returns `Result<DispatchOutcome, RecoveryRunError>` where `DispatchOutcome::{Ran(receipt), Busy, Suspended(HumanRequest), PrepareFailed(..)}` and `RecoveryRunError::ResultPersistenceUnknown` when execute succeeded but the result tx failed. Lock conflict → `Busy` (not a receipt). Compensation only when `ResolvedTool.compensation_ref` is present; else `RequestHumanDecision` (no hardcoded `"compensate"`). On dispatch: `set_recovery_state(Started)` before execute, `Finished` after result tx.

### A14 — Interpreter (`Spine`): sole-budget loop, real DAG binding, real resume
Per-node: pick first Pending node whose `InputSource::Node` deps are Done; build `PrepareRequest` with real `task_inputs` (from stored TaskSpec) + `upstream` = completed nodes' output envelopes (from store) + store-tracked `execution_generation`. Then prepare → (Ready|AwaitingApproval persist+suspend|CapabilityMissing/Denied/Failed: required?terminate:Blocked). Acquire locks via `with_claims`; revalidate (Err→release, gen+1, Pending). `commit_invocation_start(...)?` (Err(StepExhausted)→Failed). execute. `commit_invocation_result(... Decision in same tx ...)`. On NeedsRecovery: compute (action, budget_delta, new_state, human?) → ONE `commit_recovery_transition` (Planned) → then act: Retry/Alt/Reretrieve (gen bump for alt); Query/Commit/Rollback/Compensate → `RecoveryRunner` (NOT human); RequestHumanDecision → suspend. Quiescence: all Required Done→Completed; else any Suspended→WaitingForHuman; else PartiallyCompleted.
`start`: refuse to re-seed an existing run_id (idempotent — re-start ⇒ resume, never re-run side effects); compile program→graph; `validate_structure` (incl. RuntimeFeatures SubAgent reject, A2); seed budget once; drive. `resume(run_id, ev)`: if `ev` has a signed `ApprovalReceipt` → verify + `gate_admits` vs persisted subject → mark node runnable with its EXISTING persisted prepared (no re-prepare); rebuild context from `store.snapshot()`+`load_prepared` (never recompile, never re-seed); also re-dispatch any `PendingRecovery{Planned}`. `status`=read-only snapshot; `cancel`=store mark. WaitingForHuman is NOT terminal.

---

## Task list (v3)

| # | Task | Crate | Contracts |
|---|---|---|---|
| 0.1 | `agent-contracts` (CapabilityAxis/RiskLevel) + runtime re-export | contracts/runtime | — |
| 0.2 | scaffold `interpreter-protocol` (dep agent-contracts only) | protocol | — |
| 0.3 | `SPACanonicalJsonV1` (A1) + numeric/unicode vectors | protocol | A1 |
| 1.1 | graph + typed `SkillStep`/`SkillProgram`/`ProgramProvenance` (A7) | protocol | A7 |
| 1.2 | data: `DataEnvelope`/`TaintLabel`(+SkillSupplied)/`SecretBinding` | protocol | A3/A7 |
| 1.3 | invocation: `PreparedInvocation`(A6)/`ExecutorTarget`(A2)/receipt/EffectState | protocol | A2/A6 |
| 1.4 | approval (A5) + `EffectivePolicyDecision`/`ApprovalRiskRule`/`SinkClass` (A4) | protocol | A4/A5 |
| 1.5 | budget value type / recovery(+PendingRecovery,RecoveryDispatchState) / run / trace | protocol | A8 |
| 1.6 | traits: ExecutorResolver/ParameterBinder/PolicyEngine/TaintPolicy/RunStore/PayloadProtector/SecretMaterializer/NodeExecutor/Evaluator/RecoveryManager/Interpreter/3 validators + support types; **crate compiles** | protocol | all |
| 2.1 | scaffold `interpreter-runtime` | runtime | — |
| 3.0 | `program_from_manifest` adapter | runtime | — |
| 3.1 | `DefaultParameterBinder` (A3, owned BoundValue, program-trust constants) | runtime | A3/A7 |
| 3.2 | `DefaultExecutorResolver` (A2, six-scope, tool+model, evidence) | runtime | A2 |
| 3.3 | `DefaultPolicyEngine` (A4 corrected strictness) + `DefaultTaintPolicy` (SinkClass) | runtime | A4 |
| 3.4 | `DefaultSkillCompiler` (real DAG edges) + 3 validators (incl. RuntimeFeatures SubAgent reject) | runtime | A2 |
| 4.1 | `SqliteRunStore` schema + `commit_invocation_start` (A8 atomic, sole budget) + `PayloadProtector` seam (A9) | runtime | A8/A9 |
| 4.2 | `commit_invocation_result` (Decision same tx) + crash scan + `recover_effect_state` | runtime | A8 |
| 4.3 | `commit_recovery_transition` + `PendingRecovery` persistence + `snapshot`/`load_prepared` (resume) | runtime | A8 |
| 5.1 | `LockTable::with_claims` (A10, merge, guaranteed release) | runtime | A10 |
| 5.2 | approval sign/verify (keyed blake3, key_id) | runtime | A5 |
| 5.3 | `gate_admits` (full-subject equality + expiry; no token) | runtime | A5 |
| 5.4 | `DefaultNodeExecutor` prepare/revalidate/execute (A12) + Semantic backend + secret materialize_exact (A11) | runtime | A11/A12 |
| 6.1 | `DefaultEvaluator` (postconditions) | runtime | — |
| 6.2 | `DefaultRecoveryManager` (metadata-driven; EffectState-first) | runtime | A13 |
| 6.3 | `RecoveryRunner` (A13, `?` on WAL, Busy not receipt) | runtime | A13 |
| 7.1 | test scaffolding (ToolHost/ModelHost test doubles) | runtime | — |
| 7.2 | `Spine` loop (A14, sole budget, DAG binding) | runtime | A14 |
| 7.3 | real `resume`/`status`/`cancel` (store-backed; pending-recovery redispatch) | runtime | A14 |
| 8.1 | fault tests: file-based crash + reopen (invocation + pending-recovery windows) | runtime | A8 |
| 8.2 | E2E: resume-after-approval, arg-value-change invalidation, gen bump, taint deny, recovery-runner, downstream flow | runtime | all |
| 8.3 | honest coverage map + full `cargo test` | runtime | — |

**Audit checkpoint:** after Task 6.3, a code-level security audit runs BEFORE Tasks 7.x–8.x.

---

## 7 P0 acceptance tests (must pass before declaring the security core done)

1. **NodeKind dispatch:** a Semantic node with `capability_ref: None` prepares successfully via the model path (no `CapabilityMissing`); a Deterministic node with no tool grant fails.
2. **Canonical numbers:** `canonical_hash(&json!(1))` Ok + stable; `canonical_hash(&json!(1.5))` == `Err(FractionalFloat)`; `NaN`/`Inf` == `Err(NonFiniteNumber)`; no panic anywhere.
3. **Binding semantics:** optional-no-default omits the field; default value carries the program's provenance trust (an Unsigned program's default constant is `Untrusted`, NOT inheriting upstream taint and NOT auto-Trusted).
4. **Six-scope grant:** resolution fails when any one scope excludes the tool/model; on success `grant.evidence` has six per-scope hashes and `capability_grant_hash == canonical_hash(&grant)`.
5. **Policy strictness + binding:** tenant `MediumOrAbove` + tool `HighOnly` ⇒ effective `MediumOrAbove` (the stricter, lower threshold — NOT loosened); tightening any party changes `policy_hash`; an arg VALUE change (100→100000) changes `normalized_args_hash` and invalidates a prior signed approval.
6. **WAL ordering + locks:** `commit_invocation_start` failure aborts before any execute (no side effect without WAL); a lock conflict yields `Busy`, never an `ExecutionReceipt`; two SharedRead owners coexist and releasing one keeps the other's read.
7. **Atomic recovery + crash continuity:** recovery budget+state+PendingRecovery(Planned)+Decision land in one tx; a crash after that tx but before dispatch is detected (`Planned∧¬Started`) and re-dispatched on resume; approval round-trip resumes the EXACT persisted prepared (no re-prepare, no re-seed, no duplicate side effect).

## §7 coverage map (honest)

All §7 rows are `✅ real` end-to-end/store-level tests EXCEPT:
- **SubAgent execution / Unknown sub-call** → ⛔ DEFERRED — `NodeKind` exists; a SubAgent node is rejected at `validate_structure` via `RuntimeFeatures` (`GraphError::UnsupportedNodeKind`); no run/budget/persistence. (Unified: there is NO "runtime returns Permanent" path — that earlier statement is removed.)
- **TraceReplay / ReExecution** → ⛔ DEFERRED — trace types exist; the replay engine is a follow-up.

Also deferred (typed where the protocol requires, behavior out of v1, never claimed covered): full GraphPatch/replan; cross-process BudgetLease; concurrent multi-thread scheduling; full SP-B/C/D.

## Type-definition home

The corrected SP-A v1 contracts (A1–A14) are defined **here** — this plan is their single authority. Unchanged base shapes (ExecNode/ExecGraph/InputSource/DataEnvelope/NodeOutcome/EffectState/etc.) carry over from spec §2 (v5). Spec v6 delegates the corrected/added types to this plan's §A, so each type has exactly one home (no second definition, no circular reference).

## Release gate
SP-A v1 done when: every commit `cargo check`-clean; `cargo test` green workspace-wide; the 7 P0 acceptance tests pass; every `✅ real` §7 row passes as an actual fault test (not a type/helper test); SubAgent + TraceReplay clearly marked deferred (not faked-covered); code audit after Task 6.3 signed off.
