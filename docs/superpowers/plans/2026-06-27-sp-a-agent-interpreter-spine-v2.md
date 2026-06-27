# SP-A AgentInterpreter Spine Implementation Plan — v2 (security-faithful)

> ⛔ **SUPERSEDED — DO NOT EXECUTE.** This file has the dual-authority defect (v2 snippets + Phase 0.0 overrides). Replaced by `2026-06-27-sp-a-agent-interpreter-spine-v3.md` (single authority). Kept for history only.

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans. Steps use checkbox (`- [ ]`) syntax.

**Supersedes** `2026-06-27-sp-a-agent-interpreter-spine.md` (v1). v1 was structurally sound but its verbatim code under-implemented the frozen §2 (faked grants, name-only arg hashing, single-party policy, stubbed resume, no DAG, double budget) and the coverage map claimed those as covered. v2 fixes the six hard problems below. v1 stays in git for reference; **do not execute v1**.

**Goal:** Build a security-faithful AgentInterpreter spine: compile Skills into a typed `ExecGraph` (real DAG with inputs/outputs) and execute deterministically with **two-phase dispatch, real parameter binding, real capability resolution, multi-party policy, write-ahead crash safety with a single authoritative budget, persisted suspend/resume, side-effect-state-driven recovery through the standard pipeline, and information-flow (taint) enforcement.**

**Scope decisions (user-approved):**
- **Minimal-but-real** binder / resolver / policy: feature-light but NOT faked. Real values flow, grants are the intersection result, policy_hash covers the multi-party decision. Full-featured SP-C is still a later project.
- **SubAgent execution deferred:** Deterministic + Semantic kinds are fully implemented in v1 (incl. schema-constrained model call + taint sink). `SubAgent` compiles and validates, but its execution returns `ExecutionError::Permanent("subagent deferred")`; §7 SubAgent rows are marked **deferred**, not covered. `carve`/`settle` still ship at the budget layer.

**Tech Stack:** Rust, `serde`/`serde_json`, `chrono`, `blake3`, `rusqlite` (bundled, file + temp-file tests), `async-trait` + `tokio`.

**Source of truth:** `docs/superpowers/specs/2026-06-27-agent-interpreter-spine-design.md` (frozen v5). §2 authoritative; §7 is the release gate.

**Discipline:** TDD, failure-paths-first. **Every commit must `cargo check` clean** (no non-compiling intermediate states — fix for review point 19). Secrets never stored/logged in plaintext (audit uses digests; identity uses secret_ref+version+digest). No hardcoded model/paths/grants.

---

## The Six Hard Fixes (review v2 mandate) → where addressed

1. **Typed `SkillStep` + real DAG + input binding.** `SkillStep`/`SkillProgram` carry `kind:NodeKind`, `inputs:Vec<InputBinding>`, `output_schema`, `resource_claims`, `criticality`, `requires_approval`, `pre/postconditions`, `evaluator_ref` (Phase 1, Task 1.0). Compiler maps them 1:1 into `ExecNode` and builds edges from `InputSource::Node` (Phase 3, Task 3.4). Binder reads them at run time (Phase 5/7).
2. **Clean dependency direction.** New `agent-contracts` crate holds shared `CapabilityAxis`/`RiskLevel`; `interpreter-protocol` depends only on `agent-contracts` (NOT `agent-runtime`). Protocol defines its own `SkillProgram`; a runtime-side adapter converts the legacy `SkillManifest`. agent-runtime is not polluted with interpreter types (Phase 0, Tasks 0.1–0.2).
3. **`SPACanonicalJsonV1` hashing.** Renamed from "JCS-equivalent"; strict numeric canonicalization (reject NaN/Inf, integer vs float distinction fixed, no `-0.0`, no scientific notation), UTF-8, lowercase-hex blake3, with cross-impl test vectors (Phase 0, Task 0.3).
4. **Real `prepare`.** `ParameterBinder` binds actual values (Task/Node/Constant/SecretRef, JSON Pointer, defaults) → `normalized_args` with real values; `normalized_args_hash` over **values**. Secrets enter identity as `{secret_ref,version,digest}`, never plaintext (Phase 3, Task 3.1; Phase 5, Task 5.4).
5. **Real authority + multi-party policy.** `CapabilityResolver` computes the `effective_tools` six-term intersection → a real `CapabilityGrant`; `capability_grant_hash` over the **grant**. `PolicyEngine` builds `EffectivePolicyDecision` (skill/system/tenant/user/tool/env/side-effect-floor → final, strictest); `policy_hash` over the **whole decision** (Phase 3, Tasks 3.2–3.3).
6. **Single authoritative budget + atomic WAL + real resume.** Budget lives ONLY in `RunStore`; consumed inside the same transaction as state+trace. `commit_invocation_start` (persists full `PreparedInvocation` + idempotency_key + state + budget + Started) and `commit_invocation_result` (receipt + verdict + state + budget + **Decision in the same tx**) are atomic. `resume`/`status`/`cancel` rebuild run context from the store (Phase 4 + Phase 7). Generation/attempt/idempotency are real (Phase 5).

Additional review fixes folded in: RecoveryManager picks compensation from **tool metadata** (no hardcoded `"compensate"`), and only when the tool declares it — else human (Task 6.2). `RecoveryRunner` actually re-runs recovery ops through prepare→policy→approval→lock→WAL→execute (Task 6.3). `LockTable` is owner-aware (writer + reader set + RAII guard releasing only own) (Task 5.1). Crash tests use temp-file DBs with reopen (Phase 8). Taint sink is enforced in `prepare` (Task 3.3 + 5.4). NodeKind is dispatched (Task 5.4).

---

## Crate / Dependency Structure (fix #2)

```
agent-contracts            (NEW, leaf)  — CapabilityAxis, RiskLevel
   ▲                ▲
   │                │
interpreter-protocol │     — ExecGraph, SkillProgram, Invocation*, traits  (depends: agent-contracts only)
   ▲                │
   │                │
interpreter-runtime ─┴── agent-runtime   — runtime impls; adapter SkillManifest→SkillProgram lives HERE
```

- `agent-runtime` keeps `CapabilityAxis` as a re-export of `agent_contracts::CapabilityAxis` (back-compat; no churn in SP1 code).
- `interpreter-protocol` NEVER depends on `agent-runtime`.
- The legacy `SkillManifest` is NOT given interpreter fields. Instead `interpreter-runtime::adapter::program_from_manifest(&SkillManifest, steps_doc) -> SkillProgram` converts (Task 3.0). Skills author the typed program; the manifest stays as-is.

---

## File Structure (v2)

### `crates/agent-contracts` (NEW, leaf)
- `Cargo.toml` (deps: `serde`)
- `src/lib.rs` — `CapabilityAxis`, `RiskLevel` (moved from `agent-runtime::intent`).

### `crates/agent-runtime` (modified)
- `src/intent.rs` — `pub use agent_contracts::CapabilityAxis;` (re-export; keep `IntentSignal` etc.).
- `Cargo.toml` — add `agent-contracts`.

### `crates/interpreter-protocol` (deps: `agent-contracts`, serde, serde_json, chrono, blake3, async-trait)
- `src/lib.rs`
- `src/hash.rs` — `SPACanonicalJsonV1`: `canonical_hash`, `canonical_bytes`, numeric/Unicode rules.
- `src/program.rs` — typed `SkillStep`, `SkillProgram` (the compiler's INPUT contract; no string-typed fields).
- `src/graph.rs` — graph types (unchanged from v1 Task 1.1 **except** these now live alongside `program.rs`; `ExecNode`/`ExecGraph`/`InputSource`/`InputBinding`/`ConditionSpec`/etc.).
- `src/data.rs` — `DataEnvelope` etc. + `SecretBinding` (secret_ref/version/digest for identity).
- `src/invocation.rs` — `PreparedInvocation` (EXPANDED — see Task 1.3), `ExecutionReceipt`, `PrepareResult`, `PrepareError`, `NodeOutcome`, `EffectState`, `InvocationIdentity`, `ExecutorIdentity`.
- `src/approval.rs` — `ApprovalSubject` (now keyed on grant+args-value+policy-decision+idempotency hashes), `ApprovalReceipt`, `EffectivePolicyDecision`, `PolicyDecision`.
- `src/budget.rs` — `BudgetLedger` value type + `BudgetKind`/`BudgetExhausted`/`Termination`. (Authority is RunStore, not an in-memory instance.)
- `src/recovery.rs` — `FailureClass`, `Verdict`, `RecoveryAction` (compensation_ref optional, from metadata), `RecoveryContext`, `RecoveryInvocation`, `RecoveryOperationKind`.
- `src/run.rs` — `QuiescentRunStatus`, `HumanRequest`, `RunRequest`, `RunSnapshot` (full: states+human+budget), `ExternalEvent`, `CancelResult`, `ReplayMode`.
- `src/trace.rs` — `TraceEnvelope` (run_id + per-run monotonic commit_seq), `TraceEvent`, `PreparedInvocationDigest`.
- `src/traits.rs` — `SkillCompiler`, `ParameterBinder`, `CapabilityResolver`, `PolicyEngine`, `TaintPolicy`, `NodeExecutor`, `Evaluator`, `RecoveryManager`, `RunStore`, `Interpreter`, 3 graph validators; support types (`ResolvedTool` w/ recovery metadata, `CapabilityGrant`, `AuthorityEnvelope`, `ToolCatalogView`, errors).

### `crates/interpreter-runtime` (deps: interpreter-protocol, agent-runtime, agent-contracts, serde_json, chrono, blake3, rusqlite, async-trait, tokio)
- `src/lib.rs`
- `src/adapter.rs` — `program_from_manifest` (SkillManifest → SkillProgram).
- `src/compiler.rs` — `DefaultSkillCompiler` (SkillProgram → ExecGraph, real edges).
- `src/validate.rs` — `StructureValidator`/`TransitionValidator`/`AuthorityValidator`.
- `src/binder.rs` — `DefaultParameterBinder` (real value binding + value hash + secret digests).
- `src/resolver.rs` — `DefaultCapabilityResolver` (six-term intersection → `CapabilityGrant`).
- `src/policy.rs` — `DefaultPolicyEngine` (`EffectivePolicyDecision`) + `DefaultTaintPolicy` (sink rules).
- `src/store.rs` — `SqliteRunStore` (RunStore trait; atomic start/result commits; sole budget authority; full PreparedInvocation persistence; crash scan).
- `src/locks.rs` — owner-aware `LockTable` + `LockGuard`.
- `src/executor.rs` — `ToolHost`/`ModelHost` seams; `DefaultNodeExecutor` (prepare via binder+resolver+policy+taint; revalidate; execute dispatched by NodeKind; Semantic backend; SubAgent → deferred error).
- `src/evaluator.rs` — `DefaultEvaluator`.
- `src/recovery.rs` — `DefaultRecoveryManager` (metadata-driven) + `RecoveryRunner` (ops through pipeline).
- `src/interpreter.rs` — `Spine` run-to-quiescence + real `resume`/`status`/`cancel` (store-backed).
- `src/test_support.rs`, `tests/fault_injection.rs`.

---

## Revised Task List (v2)

| # | Task | Crate | Key fix |
|---|---|---|---|
| 0.1 | `agent-contracts` crate (CapabilityAxis/RiskLevel) + agent-runtime re-export | contracts/runtime | #2 |
| 0.2 | Scaffold `interpreter-protocol` (dep: agent-contracts only) | protocol | #2 |
| 0.3 | `SPACanonicalJsonV1` hashing + numeric/unicode test vectors | protocol | #3 |
| 1.0 | Typed `SkillStep`/`SkillProgram` | protocol | #1 |
| 1.1 | graph types (ExecNode/ExecGraph/InputSource/ConditionSpec) | protocol | #1 |
| 1.2 | data types + `SecretBinding` | protocol | #4 |
| 1.3 | invocation types — EXPANDED PreparedInvocation | protocol | #4/#6 |
| 1.4 | approval + `EffectivePolicyDecision` | protocol | #5 |
| 1.5 | budget / recovery / run / trace types | protocol | #6 |
| 1.6 | traits (binder/resolver/policy/taint/runstore/executor/...) + crate compiles | protocol | all |
| 2.1 | Scaffold `interpreter-runtime` | runtime | — |
| 3.0 | `program_from_manifest` adapter | runtime | #2 |
| 3.1 | `DefaultParameterBinder` (real values + value hash + secret digest) | runtime | #4 |
| 3.2 | `DefaultCapabilityResolver` (six-term intersection → grant) | runtime | #5 |
| 3.3 | `DefaultPolicyEngine` + `DefaultTaintPolicy` (sink Allow/RequireApproval/Deny) | runtime | #5 |
| 3.4 | `DefaultSkillCompiler` (real DAG edges) + 3 validators | runtime | #1 |
| 4.1 | `RunStore` trait + `SqliteRunStore` schema + atomic `commit_invocation_start` | runtime | #6 |
| 4.2 | atomic `commit_invocation_result` (Decision in same tx) + sole budget authority + crash scan | runtime | #6 |
| 4.3 | PreparedInvocation persistence + `RunSnapshot` rebuild (for resume) | runtime | #6 |
| 5.1 | owner-aware `LockTable` + `LockGuard` | runtime | #14 |
| 5.2 | approval sign/verify (keyed blake3, key_id) | runtime | — |
| 5.3 | gate (full-subject compare incl. grant/policy/args-value/idempotency hashes) | runtime | #4/#5 |
| 5.4 | `DefaultNodeExecutor` prepare(binder+resolver+policy+taint)/revalidate(gen bump)/execute(NodeKind dispatch + Semantic backend) | runtime | #4/#5/#7/#12/#13 |
| 6.1 | `DefaultEvaluator` | runtime | — |
| 6.2 | `DefaultRecoveryManager` (metadata-driven compensation) | runtime | #16 |
| 6.3 | `RecoveryRunner` (ops through standard pipeline) | runtime | #17 |
| 7.1 | interpreter test scaffolding (TestHost + ModelHost) | runtime | — |
| 7.2 | `Spine` run-to-quiescence (single budget, atomic commits, DAG binding) | runtime | #6/#11 |
| 7.3 | real `resume`/`status`/`cancel` (store-backed) | runtime | #10 |
| 8.1 | fault tests: file-based crash + reopen recovery | runtime | #15 |
| 8.2 | E2E: resume-after-approval, arg-change invalidation, generation bump, taint deny, recovery-runner, downstream input flow | runtime | #18 |
| 8.3 | honest coverage map + full `cargo test` (SubAgent/TraceReplay marked deferred) | runtime | #18 |
| — | final review + finishing-a-development-branch | — | — |

---

## Critical code (the six fixes, authoritative). Mechanical TDD wrapping (write-failing-test → run → impl → run → commit) follows v1's pattern; the code below is what must actually be written.

### Fix #3 — `hash.rs` `SPACanonicalJsonV1`

```rust
use serde::Serialize;
use serde_json::Value;

pub const CANON_VERSION: &str = "SPACanonicalJsonV1";

/// Deterministic canonical bytes: sorted object keys, strict numbers, UTF-8.
/// Rejects non-finite floats. Integers serialize without a fraction; floats use the
/// shortest round-trippable form via Rust's float Display (no exponent for our value ranges);
/// -0.0 is normalized to 0. NOT RFC 8785 — our own versioned canonicalization with test vectors.
pub fn canonical_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    let v = serde_json::to_value(value).map_err(|e| e.to_string())?;
    let mut out = String::new();
    write_canon(&v, &mut out)?;
    Ok(out.into_bytes())
}
pub fn canonical_hash<T: Serialize>(value: &T) -> String {
    let bytes = canonical_bytes(value).expect("canonicalizable");
    blake3::hash(&bytes).to_hex().to_string()
}

fn write_canon(v: &Value, out: &mut String) -> Result<(), String> {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::String(s) => out.push_str(&serde_json::to_string(s).unwrap()),
        Value::Number(n) => out.push_str(&canon_number(n)?),
        Value::Array(a) => { out.push('['); for (i,e) in a.iter().enumerate() { if i>0 {out.push(',');} write_canon(e,out)?; } out.push(']'); }
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect(); keys.sort(); // bytewise; document as UTF-8 codepoint order
            out.push('{');
            for (i,k) in keys.iter().enumerate() { if i>0 {out.push(',');}
                out.push_str(&serde_json::to_string(k).unwrap()); out.push(':'); write_canon(&m[*k], out)?; }
            out.push('}');
        }
    }
    Ok(())
}
fn canon_number(n: &serde_json::Number) -> Result<String, String> {
    if let Some(i) = n.as_i64() { return Ok(i.to_string()); }
    if let Some(u) = n.as_u64() { return Ok(u.to_string()); }
    let f = n.as_f64().ok_or("non-numeric number")?;
    if !f.is_finite() { return Err("non-finite number not permitted".into()); }
    let f = if f == 0.0 { 0.0 } else { f }; // normalize -0.0
    Ok(format!("{}", f)) // shortest round-trippable; reject exponent forms in test vectors
}
```
**Test vectors (must pass):** `{a:1,b:2}`==`{b:2,a:1}`; `1`!=`1.0`? — decision: we treat `1` and `1.0` as **distinct** (i64 vs f64) and document it (callers must not mix); `-0.0`==`0`; reject `f64::NAN`/`INFINITY` (Err); supplementary-plane char (e.g. "𝄞") stable; nested key order stable; 64-char lowercase hex.

### Fix #1 — `program.rs` typed `SkillProgram` (compiler input, no strings)

```rust
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;
use crate::graph::{NodeKind, SideEffectClass, NodeCriticality, InputBinding, ResourceClaimTemplate, ApprovalPolicy, ConditionSpec};
use agent_contracts::CapabilityAxis;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillStep {
    pub id: String,
    pub kind: NodeKind,                              // typed, fixed at compile
    pub capability_ref: Option<String>,
    pub capability: Vec<CapabilityAxis>,
    pub inputs: Vec<InputBinding>,                   // real DAG edges + Task/Constant/Secret sources
    pub output_schema: Value,
    pub side_effect: SideEffectClass,
    pub resource_claims: Vec<ResourceClaimTemplate>,
    #[serde(with = "crate::graph::dur_secs")]
    pub timeout: Duration,
    pub criticality: NodeCriticality,
    pub requires_approval: Option<ApprovalPolicy>,
    pub preconditions: Vec<ConditionSpec>,
    pub postconditions: Vec<ConditionSpec>,
    pub evaluator_ref: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SkillProgram {
    pub skill_id: String,
    pub skill_version: String,
    pub program_checksum: String,                   // canonical_hash over steps (verified at compile)
    pub steps: Vec<SkillStep>,
}
```
The compiler maps each `SkillStep` 1:1 into an `ExecNode` carrying ALL fields (no defaults), and derives edges from every `InputBinding` whose source is `InputSource::Node`.

### Fix #4/#6 — `invocation.rs` EXPANDED `PreparedInvocation`

```rust
// InvocationIdentity: logical side-effect identity (attempt NOT included).
pub struct InvocationIdentity { pub run_id: String, pub graph_revision: u32, pub node_id: String, pub execution_generation: u32 }

pub struct PreparedInvocation {
    pub identity: InvocationIdentity,
    pub executor: ExecutorIdentity,
    pub normalized_args: serde_json::Value,         // REAL bound values (secrets as SecretBinding, not plaintext)
    pub normalized_args_hash: String,               // hash over the real values
    pub grant: crate::traits::CapabilityGrant,      // resolver OUTPUT (not the request)
    pub capability_grant_hash: String,              // hash over the grant
    pub policy_decision: crate::approval::EffectivePolicyDecision,
    pub policy_hash: String,                         // hash over the whole decision
    pub resource_claims: Vec<crate::graph::ResolvedResourceClaim>,
    pub idempotency_key: Option<String>,            // present for Reversible/Irreversible
    pub approval_subject: Option<crate::approval::ApprovalSubject>,
    pub prepared_at: chrono::DateTime<chrono::Utc>,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub policy_epoch: u64,
    pub authority_epoch: u64,
    pub prepared_hash: String,                       // see below — covers everything executable
}
// prepared_hash = canonical_hash over:
//   identity, executor, normalized_args_hash, capability_grant_hash, policy_hash,
//   resource_claims, idempotency_key, approval_subject, expires_at, policy_epoch, authority_epoch.
// idempotency_key = canonical_hash(&identity) (stable across technical retries; changes only when generation bumps).
```

### Fix #5 — `approval.rs` `EffectivePolicyDecision` (multi-party)

```rust
pub enum PolicyDecision { Allow, RequireApproval, Deny }

pub struct EffectivePolicyDecision {
    pub skill: PolicyDecision,
    pub system: PolicyDecision,
    pub tenant: PolicyDecision,
    pub user: PolicyDecision,
    pub tool: PolicyDecision,
    pub environment: PolicyDecision,
    pub side_effect_floor: PolicyDecision,
    pub taint: PolicyDecision,                       // sink rule contribution
    pub final_decision: PolicyDecision,              // strictest of all the above
}

pub struct ApprovalSubject {
    pub run_id: String, pub graph_revision: u32, pub node_id: String, pub invocation_generation: u32,
    pub executor_fingerprint: String,
    pub normalized_args_hash: String,                // VALUE-based
    pub idempotency_key_hash: Option<String>,        // bound for write ops
    pub capability_grant_hash: String,               // GRANT-based
    pub policy_hash: String,                          // whole-decision-based
    pub expires_at: chrono::DateTime<chrono::Utc>,
}
```
`final_decision` = strictest (Deny > RequireApproval > Allow). Approval required iff `final_decision == RequireApproval` (Deny → node fails/blocks; Allow → no gate). `policy_hash = canonical_hash(&EffectivePolicyDecision)` so any party tightening invalidates a stale approval.

### Fix #4 — `binder.rs` `DefaultParameterBinder` (real values, value hash, secret digests)

```rust
use interpreter_protocol::graph::{InputBinding, InputSource};
use interpreter_protocol::data::DataEnvelope;
use serde_json::{Value, Map};

pub struct BindResult { pub args: Value, pub input_envelopes: std::collections::BTreeMap<String, DataEnvelope> }
pub trait SecretResolver { fn digest(&self, secret_ref: &str) -> Option<(String /*version*/, String /*digest*/)>; }

pub struct DefaultParameterBinder;
impl DefaultParameterBinder {
    /// Bind each InputBinding to a REAL value: Task (task_inputs via JSON Pointer), Node (upstream output
    /// via JSON Pointer), Constant (verbatim), SecretRef (→ {secret_ref,version,digest} — NEVER plaintext).
    /// Missing required-without-default → Err. Returns the value map (for the tool) + per-param envelopes (for taint).
    pub fn bind(&self, inputs: &[InputBinding], task_inputs: &Value,
                upstream: &std::collections::BTreeMap<String, DataEnvelope>,
                secrets: &dyn SecretResolver) -> Result<BindResult, String> {
        let mut args = Map::new();
        let mut envs = std::collections::BTreeMap::new();
        for b in inputs {
            let (val, env) = match &b.source {
                InputSource::Constant { value } => (value.clone(), DataEnvelope::trusted(value.clone())),
                InputSource::Task { json_pointer } => { let v = resolve_ptr(task_inputs, json_pointer, b)?.clone(); (v.clone(), DataEnvelope::user(v)) }
                InputSource::Node { node_id, json_pointer } => {
                    let up = upstream.get(node_id).ok_or_else(|| format!("missing upstream {node_id}"))?;
                    let v = resolve_ptr(&up.value, json_pointer, b)?.clone();
                    (v.clone(), up.derive(v)) // propagate provenance/trust/taint from upstream
                }
                InputSource::SecretRef { secret_id } => {
                    let (ver, dig) = secrets.digest(secret_id).ok_or_else(|| format!("unknown secret {secret_id}"))?;
                    let sb = serde_json::json!({ "secret_ref": secret_id, "secret_version": ver, "secret_digest": dig });
                    (sb.clone(), DataEnvelope::secret(sb))
                }
            };
            args.insert(b.as_param.clone(), val);
            envs.insert(b.as_param.clone(), env);
        }
        Ok(BindResult { args: Value::Object(args), input_envelopes: envs })
    }
}
fn resolve_ptr<'a>(root: &'a Value, ptr: &str, b: &InputBinding) -> Result<&'a Value, String> {
    match root.pointer(ptr) { Some(v) => Ok(v),
        None => b.default.as_ref().ok_or_else(|| format!("required input {} missing at {ptr}", b.as_param)) }
}
// normalized_args_hash = canonical_hash(&bind_result.args) — over VALUES (100→100000 changes the hash).
```

### Fix #5 — `resolver.rs` `DefaultCapabilityResolver` (six-term intersection → grant)

```rust
use interpreter_protocol::traits::{CapabilityResolver, CapabilityGrant, ResolvedTool, ToolCatalogView};
use interpreter_protocol::graph::ExecNode;

pub struct DefaultCapabilityResolver;
impl CapabilityResolver for DefaultCapabilityResolver {
    /// effective grant = requested ∩ catalog_allowed (reuses SP1 catalog::effective_tools semantics).
    /// Produces the resolver OUTPUT grant, NOT the node's requested capability.
    fn resolve(&self, node: &ExecNode, catalog: &dyn ToolCatalogView) -> Result<(ResolvedTool, CapabilityGrant), String> {
        let requested = node.capability_ref.as_deref().ok_or("no capability_ref")?;
        let tool = catalog.resolve_tool(requested).ok_or_else(|| format!("unresolved {requested}"))?;
        let granted_axes: Vec<_> = node.capability.iter().copied()
            .filter(|ax| catalog.axis_permitted(&tool.id, *ax)).collect();
        if granted_axes.len() != node.capability.len() {
            return Err(format!("requested axes exceed grant for {}", tool.id));  // fail-closed
        }
        Ok((tool.clone(), CapabilityGrant { axes: granted_axes, tools: vec![tool.id] }))
    }
}
// capability_grant_hash = canonical_hash(&grant).
```

### Fix #5 + #13 — `policy.rs` `DefaultPolicyEngine` + `DefaultTaintPolicy`

```rust
use interpreter_protocol::approval::{EffectivePolicyDecision, PolicyDecision};
use interpreter_protocol::graph::{ExecNode, SideEffectClass};
use interpreter_protocol::data::{DataEnvelope, TaintLabel, TrustLevel};

pub struct PolicyInputs<'a> {
    pub node: &'a ExecNode, pub system: PolicyDecision, pub tenant: PolicyDecision,
    pub user: PolicyDecision, pub tool: PolicyDecision, pub environment: PolicyDecision,
    pub input_envelopes: &'a std::collections::BTreeMap<String, DataEnvelope>,
}
pub struct DefaultPolicyEngine;
impl DefaultPolicyEngine {
    pub fn decide(&self, pi: &PolicyInputs) -> EffectivePolicyDecision {
        let skill = match &pi.node.requires_approval { Some(p) if !p.is_never() => PolicyDecision::RequireApproval, _ => PolicyDecision::Allow };
        let se_floor = match pi.node.side_effect { SideEffectClass::Irreversible => PolicyDecision::RequireApproval, _ => PolicyDecision::Allow };
        let taint = DefaultTaintPolicy.sink(pi.node.side_effect, pi.input_envelopes);
        let parts = [skill, pi.system, pi.tenant, pi.user, pi.tool, pi.environment, se_floor, taint];
        let final_decision = parts.iter().copied().fold(PolicyDecision::Allow, strictest);
        EffectivePolicyDecision { skill, system: pi.system, tenant: pi.tenant, user: pi.user, tool: pi.tool,
            environment: pi.environment, side_effect_floor: se_floor, taint, final_decision }
    }
}
fn strictest(a: PolicyDecision, b: PolicyDecision) -> PolicyDecision {
    use PolicyDecision::*; match (a,b) { (Deny,_)|(_,Deny)=>Deny, (RequireApproval,_)|(_,RequireApproval)=>RequireApproval, _=>Allow }
}

pub struct DefaultTaintPolicy;
impl DefaultTaintPolicy {
    /// Sink rules (spec §2.2): untrusted / injection-suspect data feeding a write sink escalates.
    pub fn sink(&self, se: SideEffectClass, envs: &std::collections::BTreeMap<String, DataEnvelope>) -> PolicyDecision {
        let bad = envs.values().any(|e| e.trust == TrustLevel::Untrusted || e.taint.contains(&TaintLabel::PromptInjectionSuspected));
        match (se, bad) {
            (SideEffectClass::Irreversible, true) => PolicyDecision::Deny,           // never into irreversible
            (SideEffectClass::Reversible, true) => PolicyDecision::RequireApproval,  // gated write
            _ => PolicyDecision::Allow,
        }
    }
}
```

### Fix #6 — `store.rs` `RunStore` (single budget authority, atomic commits, prepared persistence)

```rust
pub trait RunStore {
    /// Tx ONE (atomic): persist full PreparedInvocation (for resume), set node Running, consume Step from the
    /// SINGLE authoritative budget, append InvocationStarted. Err(StepExhausted) if Step==0 (no decrement).
    fn commit_invocation_start(&self, run_id: &str, prepared: &PreparedInvocation) -> Result<(), StoreError>;

    /// Tx TWO (atomic): append InvocationFinished(receipt) AND Decision AND set new node state AND apply
    /// budget delta — one transaction (Decision is NOT a separate append; fixes the v1 split-crash gap).
    fn commit_invocation_result(&self, run_id: &str, node_id: &str, receipt: &ExecutionReceipt,
                                decision: DecisionKind, new_state: NodeState, budget: &BudgetDelta) -> Result<(), StoreError>;

    fn consume_budget(&self, run_id: &str, kind: BudgetKind, n: u32) -> Result<(), StoreError>; // recovery, atomic
    fn record_suspension(&self, run_id: &str, node_id: &str, req: &HumanRequest) -> Result<(), StoreError>;
    fn load_prepared(&self, run_id: &str, node_id: &str) -> Result<Option<PreparedInvocation>, StoreError>;
    fn snapshot(&self, run_id: &str) -> Result<RunSnapshot, StoreError>;  // node states + budget + human reqs
    fn recover_effect_state(&self, run_id: &str, invocation_id: &str, se: SideEffectClass) -> Result<EffectState, StoreError>;
}
// SqliteRunStore tables: trace(run_id,commit_seq PK), node_state, budget(run_id PK), prepared(run_id,node_id,json),
// human_request(run_id,node_id,json), run_meta(next_seq). The interpreter holds NO in-memory ledger — budget is
// read+decremented inside commit_invocation_start's transaction (sole authority; fixes double-decrement).
// recover_effect_state: Started∧¬Finished → Pure/ReadOnly=None, Reversible/Irreversible=Unknown.
```

### Fix #14 — `locks.rs` owner-aware `LockTable` + RAII guard

```rust
use interpreter_protocol::graph::{AccessMode, ResolvedResourceClaim};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
struct LockState { writer: Option<String>, readers: HashSet<String> } // owner = invocation_id
#[derive(Default)]
pub struct LockTable { locks: HashMap<String, LockState> }
pub struct LockGuard { owner: String, keys: Vec<String> }

impl LockTable {
    /// Acquire all claims for `owner` atomically, in sorted-key order (deadlock-free), all-or-nothing.
    pub fn try_acquire(&mut self, owner: &str, claims: &[ResolvedResourceClaim]) -> Result<LockGuard, String> {
        let mut sorted: Vec<&ResolvedResourceClaim> = claims.iter().collect();
        sorted.sort_by(|a,b| a.key.cmp(&b.key));
        for c in &sorted {
            let st = self.locks.entry(c.key.clone()).or_default();
            let conflict = match c.access {
                AccessMode::ExclusiveWrite => st.writer.is_some() || !st.readers.is_empty(),
                AccessMode::SharedRead => st.writer.is_some(),
            };
            if conflict { return Err(format!("lock conflict: {}", c.key)); }
        }
        let mut keys = Vec::new();
        for c in &sorted {
            let st = self.locks.get_mut(&c.key).unwrap();
            match c.access { AccessMode::ExclusiveWrite => st.writer = Some(owner.into()),
                            AccessMode::SharedRead => { st.readers.insert(owner.into()); } }
            keys.push(c.key.clone());
        }
        Ok(LockGuard { owner: owner.into(), keys })
    }
    /// Release ONLY this owner's holds (a guard cannot drop another invocation's lock).
    pub fn release(&mut self, guard: &LockGuard) {
        for k in &guard.keys { if let Some(st) = self.locks.get_mut(k) {
            if st.writer.as_deref() == Some(guard.owner.as_str()) { st.writer = None; }
            st.readers.remove(&guard.owner);
        }}
    }
}
// Test: two SharedRead owners coexist; releasing one keeps the other's read held (fixes v1 map-delete bug).
```

### Fix #4/#5/#7/#12/#13 — `executor.rs` `DefaultNodeExecutor`

```rust
// Seams: ToolHost (deterministic tools), ModelHost (semantic LLM, schema-constrained). Both via async-trait.
#[async_trait] pub trait ToolHost: Send + Sync {
    async fn invoke(&self, inv: &PreparedInvocation) -> ExecutionReceipt;   // real secret re-injected here, out-of-band
    async fn epochs(&self) -> (u64, u64);
    async fn tool_present(&self, executor: &ExecutorIdentity) -> bool;
}
#[async_trait] pub trait ModelHost: Send + Sync {
    /// One schema-constrained completion; output validated against output_schema by the executor.
    async fn complete(&self, prompt: &str, output_schema: &serde_json::Value) -> Result<serde_json::Value, String>;
}

pub struct DefaultNodeExecutor<T: ToolHost, M: ModelHost> {
    pub tools: T, pub model: M, pub catalog: Box<dyn ToolCatalogView>, pub secrets: Box<dyn SecretResolver>,
    pub now: fn() -> chrono::DateTime<chrono::Utc>,
}

#[async_trait]
impl<T: ToolHost, M: ModelHost> NodeExecutor for DefaultNodeExecutor<T, M> {
    async fn prepare(&self, req: &PrepareRequest) -> PrepareResult {
        // 1) bind REAL args (values + per-param envelopes)
        let bound = match DefaultParameterBinder.bind(&req.node.inputs, &req.task_inputs, &req.upstream, &*self.secrets) {
            Ok(b) => b, Err(e) => return PrepareResult::Failed(PrepareError::Permanent(e)) };
        // 2) resolve REAL grant (intersection)
        let (tool, grant) = match DefaultCapabilityResolver.resolve(&req.node, &*self.catalog) {
            Ok(g) => g, Err(e) => return PrepareResult::CapabilityMissing { capability_ref: req.node.capability_ref.clone().unwrap_or_default(), detail: e } };
        // 3) multi-party policy + taint sink
        let decision = DefaultPolicyEngine.decide(&PolicyInputs {
            node: &req.node, system: req.system_policy, tenant: req.tenant_policy, user: req.user_policy,
            tool: req.tool_policy, environment: req.env_policy, input_envelopes: &bound.input_envelopes });
        if matches!(decision.final_decision, PolicyDecision::Deny) {
            return PrepareResult::Denied { reason: "policy/taint deny".into() }; }
        // 4) executor identity by NodeKind
        let executor = match req.node.kind {
            NodeKind::Deterministic => ExecutorIdentity::Tool { id: tool.id.clone(), version: tool.version.clone() },
            NodeKind::Semantic => ExecutorIdentity::Model { provider: self.model_provider(), model: self.model_name(), config_hash: self.model_cfg_hash() },
            NodeKind::SubAgent => return PrepareResult::Failed(PrepareError::Permanent("subagent deferred (v1)".into())),
        };
        // 5) build PreparedInvocation with REAL hashes
        let (pe, ae) = self.tools.epochs().await;
        let prepared = build_prepared(req, executor, bound.args, grant, decision, pe, ae, (self.now)());
        // 6) gate
        if matches!(prepared.policy_decision.final_decision, PolicyDecision::RequireApproval) {
            return PrepareResult::AwaitingApproval { token: prepared.prepared_hash.clone(), prepared };
        }
        PrepareResult::Ready(prepared)
    }

    async fn revalidate(&self, inv: &PreparedInvocation) -> Result<(), PrepareResult> {
        let (pe, ae) = self.tools.epochs().await;
        if pe != inv.policy_epoch || ae != inv.authority_epoch {
            // generation bump happens at re-prepare; signal stale here
            return Err(PrepareResult::Failed(PrepareError::Transient("epoch drift".into()))); }
        if (self.now)() >= inv.expires_at { return Err(PrepareResult::Failed(PrepareError::Transient("expired".into()))); }
        if !self.tools.tool_present(&inv.executor).await { return Err(PrepareResult::Failed(PrepareError::Permanent("tool gone".into()))); }
        Ok(())
    }

    async fn execute(&self, inv: &PreparedInvocation) -> ExecutionReceipt {
        match &inv.executor {
            ExecutorIdentity::Tool { .. } => self.tools.invoke(inv).await,
            ExecutorIdentity::Model { .. } => self.run_semantic(inv).await, // build taint-isolated prompt → model.complete → validate schema
            ExecutorIdentity::SubAgent { .. } => receipt_error(inv, "subagent deferred (v1)"),
        }
    }
}
// build_prepared(): execution_generation comes from req (0 first time; Spine increments on re-prepare after drift/arg change).
// idempotency_key = Some(canonical_hash(&identity)) for Reversible/Irreversible else None.
// prepared_hash = canonical_hash over (identity, executor, normalized_args_hash, capability_grant_hash,
//   policy_hash, resource_claims, idempotency_key, approval_subject, expires_at, policy_epoch, authority_epoch).
// run_semantic(): assemble prompt marking untrusted inputs as DATA-not-instructions, length-capped; reject if a
//   PromptInjectionSuspected input would reach the system instruction; validate model output vs output_schema →
//   Success(DataEnvelope{trust:Untrusted if any input untrusted}) | SchemaViolation.
```

### Fix #16 — `recovery.rs` `DefaultRecoveryManager` (metadata-driven, no hardcoded compensation)

```rust
impl RecoveryManager for DefaultRecoveryManager {
    fn recover(&self, ctx: &RecoveryContext, _ledger_view: &BudgetView) -> RecoveryAction {
        let effect = ctx.receipt.map(|r| r.effect_state).unwrap_or(EffectState::None);
        match effect {
            EffectState::Committed => match ctx.tool_recovery {            // from ResolvedTool metadata
                Some(meta) if meta.compensation_ref.is_some() =>
                    RecoveryAction::Compensate { invocation_id: inv_id(ctx), compensation_ref: meta.compensation_ref.clone().unwrap() },
                _ => RecoveryAction::RequestHumanDecision { reason: "committed effect, no compensation capability".into() },
            },
            EffectState::Prepared => match ctx.tool_recovery {
                Some(meta) if meta.supports_rollback => RecoveryAction::RollbackPrepared { invocation_id: inv_id(ctx) },
                Some(meta) if meta.supports_commit_prepared => RecoveryAction::CommitPrepared { invocation_id: inv_id(ctx) },
                _ => RecoveryAction::RequestHumanDecision { reason: "prepared effect, no resolve capability".into() },
            },
            EffectState::Unknown => match ctx.tool_recovery {
                Some(meta) if meta.supports_status_query => RecoveryAction::QueryInvocationStatus { invocation_id: inv_id(ctx) },
                _ => RecoveryAction::RequestHumanDecision { reason: "unknown effect, not queryable".into() },
            },
            EffectState::None => self.recover_clean(ctx),   // budget-gated retry/alt/reretrieve/terminate (consume via store)
        }
    }
}
// ResolvedTool gains: supports_status_query, supports_rollback, supports_commit_prepared, compensation_ref: Option<String>.
// Budget is consumed via RunStore.consume_budget (NOT an in-memory ledger) — RecoveryManager only proposes; the
// Spine/RecoveryRunner performs the atomic store consume before acting.
```

### Fix #17 — `recovery.rs` `RecoveryRunner` (recovery ops run through the standard pipeline)

```rust
pub struct RecoveryRunner<'a, T: ToolHost, M: ModelHost> { pub executor: &'a DefaultNodeExecutor<T, M>, pub store: &'a dyn RunStore }
impl<'a, T: ToolHost, M: ModelHost> RecoveryRunner<'a, T, M> {
    /// Query/Commit/Rollback/Compensate are NOT bare state edits — each becomes a RecoveryInvocation that goes
    /// through prepare→policy→approval→lock→WAL→execute and leaves its OWN ExecutionReceipt (spec §3, freeze cond #4).
    pub async fn run(&self, run_id: &str, op: &RecoveryInvocation, locks: &mut LockTable) -> ExecutionReceipt {
        let prep_req = self.build_recovery_prepare_request(run_id, op);     // capability_ref = op.capability_ref
        let prepared = match self.executor.prepare(&prep_req).await {
            PrepareResult::Ready(p) => p,
            PrepareResult::AwaitingApproval { prepared, .. } => { /* persist + surface human req */ return suspended_receipt(&prepared); }
            other => return prepare_failed_receipt(other),
        };
        let guard = match locks.try_acquire(&prepared.prepared_hash, &prepared.resource_claims) { Ok(g)=>g, Err(_) => return busy_receipt() };
        if self.executor.revalidate(&prepared).await.is_err() { locks.release(&guard); return stale_receipt(); }
        self.store.commit_invocation_start(run_id, &prepared).ok();
        let receipt = self.executor.execute(&prepared).await;              // real compensation/query tool call
        self.store.commit_invocation_result(run_id, &op_node_id(op), &receipt,
            DecisionKind::Recovered(op_node_id(op)), NodeState::Done, &BudgetDelta::none()).ok();
        locks.release(&guard);
        receipt
    }
}
// The interpreter, on a recovery action of Query/Commit/Rollback/Compensate, calls RecoveryRunner::run instead of
// downgrading to WaitingForHuman. Only RequestHumanDecision suspends.
```

### Fix #6/#10/#11 — `interpreter.rs` `Spine` (sole-budget, DAG binding, generation bump, real resume)

```rust
// Per-node loop body (sketch — full TDD steps follow v1's structure):
//   1) pick first Pending node whose Node-source deps are Done (real DAG, not flat).
//   2) build PrepareRequest WITH real data:
//        task_inputs = run's TaskSpec.inputs (loaded from store),
//        upstream    = BTreeMap<node_id, DataEnvelope> of completed nodes' outputs (loaded from store),
//        generation  = store-tracked execution_generation for this node (starts 0).
//   3) executor.prepare(&req):
//        Ready(p)                  → continue
//        AwaitingApproval{p,token} → store.record_suspension + persist prepared; node=Suspended; push HumanRequest; continue
//        CapabilityMissing/Denied/Failed → required? terminate : Blocked
//   4) acquire locks (owner = prepared.prepared_hash).
//   5) revalidate; on Err → release locks, BUMP execution_generation (store), node back to Pending (re-prepare next loop).
//   6) store.commit_invocation_start(run_id, &prepared)  // ATOMIC: persist prepared + Running + consume Step + Started.
//        Err(StepExhausted) → release, return Failed(StepExhausted).   // SINGLE budget authority; no memory ledger.
//   7) receipt = executor.execute(&prepared).
//   8) verdict = evaluator.evaluate(node, &receipt).
//        store.commit_invocation_result(... Decision IN SAME TX ...).   // atomic finish.
//      release locks.
//   9) match verdict:
//        Pass            → node Done; persist output DataEnvelope for downstream binding.
//        NeedsRecovery   → action = recovery_mgr.recover(ctx{tool_recovery from ResolvedTool}, budget_view);
//                          match action:
//                            Retry/ResolveAlternative/Reretrieve → store.consume_budget(..)?; node Pending (+gen bump for alt).
//                            Query/Commit/Rollback/Compensate    → RecoveryRunner::run(...) THROUGH the pipeline (not human).
//                            RequestHumanDecision                → node Suspended; push HumanRequest; persist.
//                            Terminate(t)                        → return Failed(t).
//        Block           → node Blocked.   Terminate(t) → Failed(t).
//   quiescence: all Required Done → Completed; else any Suspended → WaitingForHuman; else PartiallyCompleted.

#[async_trait]
impl Interpreter for Spine {
    async fn start(&self, req: RunRequest) -> QuiescentRunStatus {
        // compile program → graph; validate_structure; persist graph + task_spec + seed budget ONCE (idempotent:
        // refuse to re-seed if run_id already exists — fixes "re-start re-runs side effects").
        if self.store.run_exists(&req.run_id) { return self.resume_internal(&req.run_id).await; }
        // ... compile/validate/seed ... then drive loop.
        self.drive(&req.run_id).await
    }
    async fn resume(&self, run_id: &str, ev: ExternalEvent) -> QuiescentRunStatus {
        // 1) if ev carries a signed ApprovalReceipt: verify + gate_admits against the PERSISTED prepared's subject;
        //    on match, mark node runnable with its EXISTING prepared (no re-prepare → same tool/args/grant).
        // 2) rebuild context purely from store.snapshot() + load_prepared(); never re-seed budget; never recompile.
        self.apply_external_event(run_id, ev).await;
        self.resume_internal(run_id).await
    }
    async fn cancel(&self, run_id: &str) -> CancelResult { self.store.mark_cancelled(run_id) }
    async fn status(&self, run_id: &str) -> RunSnapshot { self.store.snapshot(run_id).unwrap() } // read-only
}
// resume_internal/drive share the same loop, seeded from store.snapshot() (node states, budget, suspensions) — so a
// crash or an approval round-trip resumes the EXACT persisted PreparedInvocation. WaitingForHuman is no longer terminal.
```

---

## Carried over unchanged from v1 (still correct)

These v1 task code blocks are correct as-is and are reused verbatim (cite v1 plan section):
- `data.rs` `DataEnvelope`/`TaintLabel`/`Provenance` + `merge_trust` (v1 Task 1.2) — plus add `SecretBinding` constructors `trusted/user/secret/derive` used by the binder.
- `budget.rs` `BudgetLedger`/`BudgetKind`/`Termination` value types (v1 Task 2.3) — but it is a VALUE type only; authority lives in `RunStore`.
- `recovery.rs` `FailureClass`/`Verdict`/`StepEvidence`/`RecoveryContext` (v1 Task 2.4) — plus `ctx.tool_recovery` field.
- `run.rs`/`trace.rs` (v1 Task 2.5) — `RunSnapshot` expanded to carry budget + human requests.
- `evaluator.rs` `DefaultEvaluator` (v1 Task 6.1) — unchanged.
- `validate.rs` structure/transition/authority validators (v1 Tasks 3.2–3.3) — unchanged (criticality rule already correct).
- `approval.rs` sign/verify keyed-blake3 (v1 Task 5.2) — unchanged.

## §7 Coverage Map (v2 — honest)

| §7 scenario | Status | Where |
|---|---|---|
| 写库成功后超时 → Unknown | ✅ real | 4.2 + 8.1 (file-based crash + reopen) |
| 纯/只读崩溃 → 可重试 | ✅ real | 4.2 + 8.1 |
| 工具完成、写回执前崩溃 → Unknown | ✅ real | 8.1 (temp-file DB, kill between tx1/tx2, reopen, scan) |
| 重试复用同一幂等键(脊柱侧) | ✅ real | 5.4 (key from identity) + 8.2 |
| **参数被改 → 审批失效** | ✅ real | 5.3 gate over VALUE-based args hash + 8.2 (change 100→100000 invalidates) |
| **审批挂起后 resume 执行原 prepared** | ✅ real | 7.3 + 8.2 (persisted prepared, no re-prepare) |
| **prepare↔execute epoch 变 → 世代+1 重 prepare** | ✅ real | 5.4 + 7.2 + 8.2 |
| 审批过期 → 不执行 | ✅ real | 5.3 expiry |
| Model 节点需审批 | ✅ real | 5.4 Semantic dispatch + fingerprint |
| 伪造审批 → 拒 | ✅ real | 5.2 + 8.1 |
| Semantic 非 Pure → 拒 | ✅ real | 3.4 validator |
| 全部挂起 → WaitingForHuman | ✅ real | 7.2 |
| **审计不含明文参数/密钥** | ✅ real | 1.2 SecretBinding + trace digest (no raw args) |
| **多锁:共享读共存、释放只放自己** | ✅ real | 5.1 owner-aware + 8.x |
| **Unknown + 不可查工具 → 人工** | ✅ real | 6.2 metadata-driven + 8.2 |
| **恢复操作走标准管线(独立回执)** | ✅ real | 6.3 RecoveryRunner + 8.2 |
| **taint sink:注入嫌疑 → Irreversible 拒** | ✅ real | 3.3 + 5.4 + 8.2 |
| **下游节点消费上游输出(真实 DAG)** | ✅ real | 3.4 edges + 7.2 binding + 8.2 |
| postcondition 不达 → NeedsRecovery | ✅ real | 6.1 |
| Step 预算耗尽 → 终止(单一账本) | ✅ real | 4.x + 7.2 |
| **SubAgent 含 Unknown 子调用** | ⛔ DEFERRED | type compiles/validates; execution returns Permanent("subagent deferred"); NOT claimed covered |
| **TraceReplay 完整重建** | ⛔ DEFERRED | trace types exist; replay engine is a follow-up |

**Deferred (explicit, NOT claimed):** SubAgent execution + carve/settle sub-run + summary aggregation; TraceReplay/ReExecution engine; full GraphPatch/replan; cross-process BudgetLease; concurrent (multi-thread) scheduling; full-featured SP-B/C/D. These remain typed where the frozen protocol requires, but their behavior is out of SP-A v1 and the coverage map says so.

## Release gate (v2)

SP-A v1 is done when: (a) `cargo check` clean at every commit; (b) `cargo test` green workspace-wide; (c) every ✅-real row above passes as an actual end-to-end or store-level fault test (not a type/helper test); (d) no faked grant/policy/args — verified by a test asserting `prepared.capability_grant_hash == canonical_hash(resolver_output)` and `normalized_args_hash` changes with a value change.

---

# Phase 0.0 — Security-semantics closure (MANDATORY before any agent executes Phase 0–6)

These seven corrections **supersede** the conflicting snippets in the "Critical code" section above. Implement them as written. After Phase 0–6, a code audit runs before Phase 7 (Interpreter) and Phase 8 (fault matrix).

## 0.0-1 — Executor resolution dispatched by NodeKind (Semantic does NOT use the tool resolver)

Replace the single `DefaultCapabilityResolver.resolve(...)` call in `prepare()` with a kind-dispatched `ExecutorResolver`. A Semantic node must resolve a *model* executor and a model grant — never require a tool `capability_ref`.

```rust
pub enum ResolvedExecutor {
    Tool { tool: ResolvedTool, grant: CapabilityGrant },
    Model { model: ResolvedModel, grant: CapabilityGrant },
    SubAgent { profile: ResolvedAgentProfile, grant: CapabilityGrant }, // v1: never reached (rejected at validation, see 0.0-8)
}
pub trait ExecutorResolver {
    fn resolve(&self, node: &ExecNode, ctx: &ResolutionContext) -> Result<ResolvedExecutor, ResolveError>;
}
// DefaultExecutorResolver:
//   Deterministic => tool path: resolve_tool + six-scope grant (0.0-4) + tool sink classes (0.0-9)
//   Semantic      => model path: resolve_model + model grant (axes from node.capability ∩ model-allowed);
//                    NO tool lookup; data-egress/model policy evaluated instead.
//   SubAgent      => Err(ResolveError::UnsupportedNodeKind)  // defense in depth; primary reject is validation.
// prepare() calls executor_resolver.resolve(...) and matches the variant to build the executor identity + grant.
```

## 0.0-2 — Canonical numbers coherent + `Result` (no panic, no `1.0==1` contradiction, no exponent)

Decision (chosen): **forbid fractional JSON floats in hashed payloads.** Integers hash as their decimal form; any non-integer-valued float → `Err`. Money/precision fields MUST be passed as string-decimal objects (`{"decimal":"123.4500","scale":4}`), never JSON floats. This removes all float-canonicalization ambiguity and the `1.0` problem (there are no fractional floats to canonicalize). `canonical_hash` returns `Result` and never panics on security inputs.

```rust
#[derive(Debug)] pub enum CanonicalizationError { NonFiniteNumber, FractionalFloat, Serialize(String) }

pub fn canonical_hash<T: Serialize>(value: &T) -> Result<String, CanonicalizationError> {
    Ok(blake3::hash(&canonical_bytes(value)?).to_hex().to_string())
}
fn canon_number(n: &serde_json::Number) -> Result<String, CanonicalizationError> {
    if let Some(i) = n.as_i64() { return Ok(i.to_string()); }
    if let Some(u) = n.as_u64() { return Ok(u.to_string()); }
    let f = n.as_f64().ok_or(CanonicalizationError::Serialize("number".into()))?;
    if !f.is_finite() { return Err(CanonicalizationError::NonFiniteNumber); }
    if f.fract() != 0.0 { return Err(CanonicalizationError::FractionalFloat); } // callers use string decimals
    Ok(format!("{}", f as i128))
}
```
All call sites that build `*_hash` must propagate the `Result` (no `expect`). Test vectors: integer stable; `NAN`/`INFINITY`→Err; `1.5`→Err (forces string-decimal); key-order independence; supplementary-plane chars stable; 64-char lowercase hex. Object key sort documented as bytewise over UTF-8 (note: equals UTF-8 codepoint order for BMP; acceptable for our key space which is ASCII identifiers).

## 0.0-3 — Binder returns owned `BoundValue`; explicit optional/default semantics

```rust
pub enum BoundValue { Present { value: Value, envelope: DataEnvelope }, Omitted }

pub fn resolve_binding(b: &InputBinding, task: &Value, upstream: &BTreeMap<String, DataEnvelope>,
                       secrets: &dyn SecretResolver) -> Result<BoundValue, BindError> {
    let found: Option<(Value, DataEnvelope)> = match &b.source {
        InputSource::Constant { value } => Some((value.clone(), DataEnvelope::trusted(value.clone()))),
        InputSource::Task { json_pointer } => task.pointer(json_pointer).map(|v| (v.clone(), DataEnvelope::user(v.clone()))),
        InputSource::Node { node_id, json_pointer } => upstream.get(node_id)
            .and_then(|up| up.value.pointer(json_pointer).map(|v| (v.clone(), up.derive(v.clone())))),
        InputSource::SecretRef { secret_id } => {
            let (ver, dig) = secrets.digest(secret_id).ok_or(BindError::UnknownSecret(secret_id.clone()))?;
            let sb = serde_json::json!({ "secret_ref": secret_id, "secret_version": ver, "secret_digest": dig });
            Some((sb.clone(), DataEnvelope::secret(sb)))
        }
    };
    match found {
        Some((value, envelope)) => Ok(BoundValue::Present { value, envelope }),     // path exists → real value+envelope
        None => match (&b.default, b.required) {
            (Some(d), _) => Ok(BoundValue::Present { value: d.clone(), envelope: DataEnvelope::trusted(d.clone()) }), // default = Trusted Constant (NOT inheriting missing-upstream taint)
            (None, false) => Ok(BoundValue::Omitted),                                // optional, no default → omit field entirely
            (None, true)  => Err(BindError::MissingRequired(b.as_param.clone())),     // required, no default → error
        },
    }
}
// Binder assembles args: insert only Present values; Omitted params are absent from the args object.
// normalized_args_hash = canonical_hash over the assembled (value) object — propagates Result (0.0-2).
```

## 0.0-4 — Resolver consumes all six authorization scopes + grant evidence

```rust
pub struct ResolutionContext {
    pub system_tools: ToolSet, pub tenant_tools: ToolSet, pub user_tools: ToolSet,
    pub skill_tools: ToolSet, pub delegated_tools: ToolSet, pub environment_tools: ToolSet,
}
pub struct GrantEvidence { pub system_hash: String, pub tenant_hash: String, pub user_hash: String,
    pub skill_hash: String, pub delegation_hash: String, pub environment_hash: String }
pub struct CapabilityGrant { pub axes: Vec<CapabilityAxis>, pub tools: Vec<String>, pub evidence: GrantEvidence }

// resolve (tool path): tool must be in the intersection of ALL SIX scopes; axes intersected with what each scope
// permits. effective_tools = system ∩ tenant ∩ user ∩ skill ∩ delegated ∩ environment (reuse SP1 effective_tools
// six-term logic). evidence = per-scope canonical_hash of that scope's tool set, so the grant PROVES it came from
// the intersection, not an ad-hoc construction. capability_grant_hash = canonical_hash(&grant) (covers evidence).
// If the requested tool/axes are not in the intersection → ResolveError (fail-closed). Delegation None ⇒ ALL
// (per SP1 semantics), represented as the full set in ctx.delegated_tools.
```

## 0.0-5 — Full ApprovalMode/TTL/Risk preserved + random approval token

```rust
pub struct EffectivePolicyDecision {
    pub sources: PolicySources,                       // per-party PolicyDecision (skill/system/tenant/user/tool/env/se_floor/taint)
    pub final_decision: PolicyDecision,               // strictest
    pub effective_approval: Option<EffectiveApprovalPolicy>, // Some iff final_decision == RequireApproval
}
pub struct EffectiveApprovalPolicy { pub mode: ApprovalMode, pub ttl: Duration, pub min_risk: RiskLevel, pub reasons: Vec<String> }
// strictness: Mode Always>OncePerInvocation>OncePerNode>Never; Risk = max(min_risk over requiring parties);
//             TTL = min(ttl over requiring parties); Decision Deny>RequireApproval>Allow.
// policy_hash = canonical_hash(&EffectivePolicyDecision) — covers mode/ttl/risk so any tightening invalidates a stale approval.

// Approval token is an unpredictable nonce, NOT prepared_hash:
pub struct ApprovalRequest { pub approval_id: String, pub token_hash: String, pub subject: ApprovalSubject }
// token = CSPRNG nonce (e.g. 32 random bytes, hex). Store token_hash = canonical_hash(&token). prepared_hash is for
// binding/identity only. PrepareResult::AwaitingApproval carries { request: ApprovalRequest, prepared }.
// expires_at on the subject = prepared_at + effective_approval.ttl (mode/risk recorded for the approver UI + audit).
```

## 0.0-6 — RecoveryRunner must propagate WAL errors; lock conflict is scheduling state, not a receipt

```rust
pub enum RecoveryRunError { ResultPersistenceUnknown { invocation_id: String, source: StoreError }, Prepare(PrepareResult), Stale, StartPersist(StoreError) }
pub enum DispatchOutcome { Ran(ExecutionReceipt), Busy, Suspended(HumanRequest), PrepareFailed(PrepareResult) }

impl RecoveryRunner {
    pub async fn run(&self, run_id: &str, op: &RecoveryInvocation, locks: &mut LockTable)
        -> Result<DispatchOutcome, RecoveryRunError> {
        let prepared = match self.executor.prepare(&self.build_req(run_id, op)).await {
            PrepareResult::Ready(p) => p,
            PrepareResult::AwaitingApproval { request, .. } => return Ok(DispatchOutcome::Suspended(HumanRequest::Approval { token: request.token_hash })),
            other => return Ok(DispatchOutcome::PrepareFailed(other)),
        };
        let lease = match locks.with_claims_begin(&prepared.identity_key(), &prepared.resource_claims) {
            Ok(l) => l, Err(_) => return Ok(DispatchOutcome::Busy),   // Busy ≠ ExecutionReceipt
        };
        if self.executor.revalidate(&prepared).await.is_err() { lease.release(); return Err(RecoveryRunError::Stale); }
        self.store.commit_invocation_start(run_id, &prepared).map_err(RecoveryRunError::StartPersist)?; // ? NOT .ok()
        let receipt = self.executor.execute(&prepared).await;        // only after WAL start is durable
        let res = self.store.commit_invocation_result(run_id, &op.node_id, &receipt,
            DecisionKind::Recovered(op.node_id.clone()), NodeState::Done, &BudgetDelta::none());
        lease.release();
        match res { Ok(()) => Ok(DispatchOutcome::Ran(receipt)),
            Err(e) => Err(RecoveryRunError::ResultPersistenceUnknown { invocation_id: receipt.invocation_id, source: e }) }
    }
}
// SAME rule applies to the main interpreter loop: commit_invocation_start with `?`/explicit handling — never `.ok()`
// before an external call. Lock conflict in the main loop → mark node Blocked/Deferred, not a fake receipt.
```

## 0.0-7 — Recovery budget + state + Decision in one atomic transaction

`consume_budget` becomes a private helper inside the store; the interpreter/RecoveryRunner uses ONE atomic call so a crash can never leave "budget spent but no recovery Decision".

```rust
// RunStore (public):
fn commit_recovery_transition(&self, run_id: &str, node_id: &str, action: &RecoveryAction,
    budget_delta: &BudgetDelta, new_state: NodeState, human: Option<&HumanRequest>,
    decision: DecisionKind) -> Result<(), StoreError>;
// One transaction: apply budget_delta + record action + set node state + (optional) persist HumanRequest + append Decision.
// consume_budget(...) is now a private fn used INSIDE commit_invocation_start / commit_recovery_transition only.
// Spine: on a NeedsRecovery verdict it computes (action, budget_delta, new_state, human?) then makes ONE
// commit_recovery_transition call; only after it returns Ok does it act (retry/dispatch RecoveryRunner/suspend).
```

## 0.0-8 (P1) — Deferred SubAgent rejected at validation, not at runtime

```rust
pub struct RuntimeFeatures { pub supported_node_kinds: std::collections::BTreeSet<NodeKind> } // v1 = {Deterministic, Semantic}
// StructureValidator gains a RuntimeFeatures and rejects unsupported kinds up front:
//   if !features.supported_node_kinds.contains(&node.kind) => Err(GraphError::UnsupportedNodeKind(node.id, node.kind))
// So a SubAgent-containing Skill fails compile/validation (before any prepare/persist/schedule), not after.
// Enabling SubAgent later = add NodeKind::SubAgent to RuntimeFeatures + implement its executor path.
```

## 0.0-9 (P1) — Taint sink keyed on SinkClass, not just SideEffectClass

```rust
pub enum SinkClass { StructuredData, FilePath, Sql, ShellCommand, Url, TradeInstruction, ModelSystemInstruction, ExternalDataEgress }
// ResolvedTool/ResolvedModel gain: pub sink_classes: Vec<SinkClass>. Per-param sink mapping comes from tool metadata.
// DefaultTaintPolicy.sink(side_effect, sink_classes, input_envelopes) — minimum hard rules (v1):
//   untrusted/PromptInjectionSuspected input reaching a param whose sink ∈
//     {ShellCommand, Sql, TradeInstruction, ExternalDataEgress, ModelSystemInstruction} => Deny
//   reaching {FilePath, Url} or any Reversible write => RequireApproval
//   StructuredData / pure-read => Allow
// A ReadOnly-but-SQL tool is therefore still gated/denied for tainted input (fixes "ReadOnly looks safe" hole).
```

## 0.0-10 (P1) — Locks: guaranteed release (closure/lease) + same-key merge

```rust
// Prefer a scoped API that cannot leak on early return/panic:
impl LockTable {
    pub async fn with_claims<F, Fut, R>(&shared, owner: &str, claims: &[ResolvedResourceClaim], f: F) -> Result<R, LockError>
        where F: FnOnce() -> Fut, Fut: std::future::Future<Output = R>;
    // acquires (merging duplicate keys: ExclusiveWrite supersedes SharedRead for the same key+owner), runs f,
    // releases in all paths. (Backed by Arc<Mutex<Inner>> so a Drop guard also releases.)
}
// If a manual handle is exposed, name it LockLease (explicit release) — never call a non-Drop struct "LockGuard".
```

## 0.0-11 (P1) — Secrets materialized at the EXACT prepared version

```rust
pub trait SecretMaterializer {
    fn materialize_exact(&self, secret_ref: &str, version: &str, expected_digest: &str) -> Result<SecretMaterial, SecretError>;
}
// ToolHost.invoke uses materialize_exact(ref, prepared_version, prepared_digest) — never "latest". On
// VersionMismatch/DigestMismatch => the invocation is invalid: PreparedInvocation discarded, execution_generation+1,
// re-prepare (and re-approve if required). Real secret material never enters trace/args (only ref+version+digest).
```

## 0.0-12 (P1) — JSON Schema validation: fixed draft + implementation

```rust
// Semantic output_schema validation uses JSON Schema Draft 2020-12 via the `jsonschema` crate (add to
// interpreter-runtime deps). output_schema: serde_json::Value is COMPILED once per node and validated against the
// model output; failure => NodeOutcome::SchemaViolation. `output_schema: Value` is NOT itself "validation done".
```

## Phase 0.0 acceptance

Phase 0.0 is complete when these are written into the protocol/runtime task code AND unit tests assert: (1) a Semantic node with no tool `capability_ref` prepares successfully via the model path; (2) `canonical_hash(1.5)` is `Err`, integers stable, no panic; (3) optional-no-default binding omits the field, default does not inherit upstream taint; (4) a grant carries six-scope evidence and resolution fails when a scope excludes the tool; (5) tightening any party's policy changes `policy_hash`; approval token ≠ prepared_hash; (6) `commit_invocation_start` failure aborts before any execute; lock conflict yields Busy not a receipt; (7) recovery budget+state+Decision land in one transaction (crash between leaves them consistent). **Only then** may agents run Phase 0–6. A code audit precedes Phase 7–8.
