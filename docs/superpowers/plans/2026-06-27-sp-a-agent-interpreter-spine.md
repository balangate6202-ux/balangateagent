# SP-A AgentInterpreter Spine Implementation Plan

> ⛔ **SUPERSEDED — DO NOT EXECUTE.** Replaced by `2026-06-27-sp-a-agent-interpreter-spine-v3.md` (single authority). Kept for history only.

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build the AgentInterpreter spine — compile Skills into a typed `ExecGraph` and execute it deterministically with two-phase dispatch, write-ahead crash safety, side-effect-state-driven recovery, and approval bound to concrete invocations.

**Architecture:** Two new crates. `interpreter-protocol` holds the frozen §2 types + traits as pure contracts (no runtime logic). `interpreter-runtime` implements the traits: SkillCompiler, two-phase NodeExecutor (`prepare`/`revalidate`/`execute`), SQLite write-ahead store (two transactions per node), Evaluator, RecoveryManager (recovery ops run back through the same pipeline), and the run-to-quiescence Interpreter loop. Reuses `agent-runtime`'s `CapabilityAxis`, `SkillManifest`, and `autonomy` patterns; does NOT reuse `control.rs::BudgetLedger` (semantics differ — protocol defines its own).

**Tech Stack:** Rust, `serde`/`serde_json`, `chrono` (UTC timestamps), `blake3` (canonical hashing), `rusqlite` (bundled, WAL store), `async-trait` + `tokio` (async traits/tests).

**Source of truth:** `docs/superpowers/specs/2026-06-27-agent-interpreter-spine-design.md` (frozen v5). §2 is the authoritative protocol; §7 is the fault-injection release gate. Every type/signature below is copied from the frozen spec — do not improvise alternatives.

**Discipline:** TDD, failure-paths-first. The §7 fault matrix is the acceptance gate; its scenarios are written as tests in Phase 8 but each runtime phase adds the unit-level failure tests it enables. DRY, YAGNI, frequent commits. Secrets never logged or stored raw (audit uses digests). No hardcoded model/paths.

---

## File Structure

### New crate `crates/interpreter-protocol` (pure contracts)
- `Cargo.toml` — deps: `serde`, `serde_json`, `chrono`, `blake3`, `async-trait`; `agent-runtime` (for `CapabilityAxis`).
- `src/lib.rs` — module decls + re-exports.
- `src/hash.rs` — `canonical_hash(&T)`: RFC 8785-style JCS over serde_json + BLAKE3 + lowercase hex. Single hashing authority.
- `src/graph.rs` — `NodeKind`, `SideEffectClass`, `AccessMode`, `ResourceClaimTemplate`, `ResolvedResourceClaim`, `ApprovalMode`, `ApprovalPolicy`, `InputSource`, `InputBinding`, `NodeCriticality`, `ConditionKind`, `ConditionSpec`, `ExecNode`, `ExecGraph`, `NodeState`.
- `src/data.rs` — `TrustLevel`, `TaintLabel`, `Provenance`, `DataEnvelope`, `NodeCtx`.
- `src/invocation.rs` — `EffectState`, `InvocationIdentity`, `ExecutorIdentity`, `PrepareRequest`, `PreparedInvocation`, `PrepareResult`, `PrepareError`, `NodeOutcome`, `ExecutionReceipt`, `SubAgentExecutionSummary`.
- `src/approval.rs` — `ApprovalSubject`, `ApprovalDecision`, `ApprovalReceipt`.
- `src/budget.rs` — `BudgetKind`, `BudgetExhausted`, `BudgetLedger`, `Termination`.
- `src/recovery.rs` — `FailureClass`, `Verdict`, `StepEvidence`, `RecoveryAction`, `RecoveryContext`, `RecoveryOperationKind`, `RecoveryInvocation`.
- `src/run.rs` — `ReplayMode`, `HumanRequest`, `QuiescentRunStatus`, `CancelResult`, `RunRequest`, `RunSnapshot`, `ExternalEvent`.
- `src/trace.rs` — `LogicalOrder`, `DecisionPhase`, `DecisionKind`, `ExecEvent`, `PreparedInvocationDigest`, `TraceEvent`, `TraceEnvelope`.
- `src/traits.rs` — `SkillCompiler`, `NodeExecutor`, `Evaluator`, `RecoveryManager`, `Interpreter`, `GraphValidator`, `GraphTransitionValidator`, `PolicyValidator`; plus support types `ResolvedTool`, `CapabilityGrant`, `AuthorityEnvelope`, `RunSnapshot` refs, error enums `CompileError`/`GraphError`/`TransitionError`/`PolicyError`, `ExecutionError`, `TaskSpec`.

### New crate `crates/interpreter-runtime` (implementations)
- `Cargo.toml` — deps: `interpreter-protocol`, `agent-runtime`, `serde`/`serde_json`, `chrono`, `blake3`, `rusqlite` (bundled), `async-trait`, `tokio`.
- `src/lib.rs` — module decls.
- `src/compiler.rs` — `DefaultSkillCompiler` (Skill.steps → ExecGraph).
- `src/validate.rs` — `StructureValidator`, `TransitionValidator`, `AuthorityValidator`.
- `src/store.rs` — `SqliteRunStore`: two-transaction WAL commit, trace append (monotonic per-run `commit_seq`), crash-recovery scan (Started∧¬Finished → Unknown), digest redaction.
- `src/locks.rs` — `LockTable`: ordered multi-lock acquire (all-or-release).
- `src/executor.rs` — `DefaultNodeExecutor` (`prepare`/`revalidate`/`execute`) + `ToolHost` trait + `ScriptedToolHost` (test double for fault injection).
- `src/approval.rs` — `ApprovalAuthority` (sign/verify via blake3 keyed-hash), `ApprovalStore`, gate helper, multi-party `effective_approval`.
- `src/evaluator.rs` — `DefaultEvaluator` (condition checks → Verdict).
- `src/recovery.rs` — `DefaultRecoveryManager` + `RecoveryRunner` (wraps recovery ops as RecoveryInvocation through the pipeline).
- `src/interpreter.rs` — `SpineInterpreter` run-to-quiescence loop, scheduling, suspend/resume/cancel/status.
- `tests/fault_injection.rs` — §7 matrix as integration tests.

---

## Phase 0 — Scaffold + hashing authority

### Task 0.1: Create `interpreter-protocol` crate skeleton

**Files:**
- Create: `crates/interpreter-protocol/Cargo.toml`
- Create: `crates/interpreter-protocol/src/lib.rs`
- Modify: `Cargo.toml` (workspace `members`)

- [ ] **Step 1: Add the crate to the workspace**

In root `Cargo.toml`, add to `members`:
```toml
    "crates/interpreter-protocol",
    "crates/interpreter-runtime",
```

- [ ] **Step 2: Write `crates/interpreter-protocol/Cargo.toml`**

```toml
[package]
name = "interpreter-protocol"
version = "0.1.0"
edition = "2021"

[dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1"
chrono = { version = "0.4", features = ["serde"] }
blake3 = "1"
async-trait = "0.1"
agent-runtime = { path = "../agent-runtime" }
```

- [ ] **Step 3: Write `src/lib.rs` with empty module decls**

```rust
//! interpreter-protocol — frozen SP-A v1 contracts (spec §2). Pure types + traits, no runtime logic.
pub mod hash;
pub mod graph;
pub mod data;
pub mod invocation;
pub mod approval;
pub mod budget;
pub mod recovery;
pub mod run;
pub mod trace;
pub mod traits;
```

- [ ] **Step 4: Create empty module files so it compiles**

Create each of `src/{hash,graph,data,invocation,approval,budget,recovery,run,trace,traits}.rs` containing only:
```rust
// filled in by later tasks
```

- [ ] **Step 5: Verify it compiles**

Run: `cargo build -p interpreter-protocol`
Expected: success (empty crate).

- [ ] **Step 6: Commit**

```bash
git add Cargo.toml crates/interpreter-protocol
git commit -m "feat(sp-a): scaffold interpreter-protocol crate"
```

### Task 0.2: Canonical hashing authority (`hash.rs`)

The spec mandates ONE hashing scheme for all `*_hash`/`*_checksum`/`fingerprint`/`prepared_hash`: JSON canonicalization → BLAKE3 → lowercase hex. `serde_json::Value` with sorted keys gives us deterministic JCS-equivalent bytes.

**Files:**
- Modify: `crates/interpreter-protocol/src/hash.rs`

- [ ] **Step 1: Write the failing test**

```rust
// src/hash.rs
use serde::Serialize;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_hash_is_key_order_independent() {
        let a = json!({"b": 1, "a": 2});
        let b = json!({"a": 2, "b": 1});
        assert_eq!(canonical_hash(&a), canonical_hash(&b));
    }

    #[test]
    fn canonical_hash_is_lowercase_hex_64() {
        let h = canonical_hash(&json!({"x": 1}));
        assert_eq!(h.len(), 64);
        assert!(h.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn canonical_hash_distinguishes_values() {
        assert_ne!(canonical_hash(&json!({"x": 1})), canonical_hash(&json!({"x": 2})));
    }
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p interpreter-protocol hash::`
Expected: FAIL — `canonical_hash` not found.

- [ ] **Step 3: Implement `canonical_hash`**

```rust
// at top of src/hash.rs (above the tests module)
use serde::Serialize;
use serde_json::Value;

/// Canonicalize to a stable byte string (sorted object keys, UTF-8), then BLAKE3, lowercase hex.
/// Single hashing authority for the whole protocol (spec §2.4 hash规范).
pub fn canonical_hash<T: Serialize>(value: &T) -> String {
    let v = serde_json::to_value(value).expect("serializable");
    let mut buf = String::new();
    write_canonical(&v, &mut buf);
    blake3::hash(buf.as_bytes()).to_hex().to_string()
}

fn write_canonical(v: &Value, out: &mut String) {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 { out.push(','); }
                out.push_str(&serde_json::to_string(k).unwrap());
                out.push(':');
                write_canonical(&map[*k], out);
            }
            out.push('}');
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, e) in arr.iter().enumerate() {
                if i > 0 { out.push(','); }
                write_canonical(e, out);
            }
            out.push(']');
        }
        other => out.push_str(&serde_json::to_string(other).unwrap()),
    }
}
```

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p interpreter-protocol hash::`
Expected: PASS (3 tests).

- [ ] **Step 5: Commit**

```bash
git add crates/interpreter-protocol/src/hash.rs
git commit -m "feat(sp-a): canonical hashing authority (JCS + blake3 + lowercase hex)"
```

---

## Phase 1 — Graph & data model (protocol §2.1–§2.2)

### Task 1.1: Graph types (`graph.rs`)

**Files:**
- Modify: `crates/interpreter-protocol/src/graph.rs`

- [ ] **Step 1: Write the types (copied verbatim from spec §2.1)**

```rust
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;
use agent_runtime::intent::CapabilityAxis;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeKind { Deterministic, Semantic, SubAgent }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SideEffectClass { Pure, ReadOnly, Reversible, Irreversible }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessMode { SharedRead, ExclusiveWrite }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceClaimTemplate { pub namespace: String, pub key_from_param: Option<String>, pub access: AccessMode }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedResourceClaim { pub key: String, pub access: AccessMode }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalMode { Never, OncePerInvocation, OncePerNode, Always }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RiskLevel { Low, Medium, High }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalPolicy { pub reason: String, pub mode: ApprovalMode, pub min_risk: RiskLevel, pub ttl_secs: u64 }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum InputSource {
    Task { json_pointer: String },
    Node { node_id: String, json_pointer: String },
    Constant { value: Value },
    SecretRef { secret_id: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InputBinding {
    pub source: InputSource,
    pub as_param: String,
    pub required: bool,
    pub default: Option<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeCriticality { Required, Optional }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConditionKind { NumericMin, NumericMax, Equals, Exists }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConditionSpec { pub kind: ConditionKind, pub json_pointer: String, pub value: Value }

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExecNode {
    pub id: String,
    pub kind: NodeKind,
    pub capability: Vec<CapabilityAxis>,        // requested, NOT a grant
    pub capability_ref: Option<String>,
    pub inputs: Vec<InputBinding>,
    pub output_schema: Value,                    // all kinds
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
pub struct ExecGraph {
    pub graph_id: String,
    pub revision: u32,
    pub protocol_version: String,
    pub compiler_version: String,
    pub task_spec_hash: String,
    pub skill_id: String,
    pub skill_checksum: String,
    pub nodes: Vec<ExecNode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeState { Pending, Running, Suspended, Done, Failed, Blocked }

// Duration <-> secs for serde (Duration isn't serde by default in a stable way we want).
pub(crate) mod dur_secs {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::time::Duration;
    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> { s.serialize_u64(d.as_secs()) }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        Ok(Duration::from_secs(u64::deserialize(d)?))
    }
}
```

- [ ] **Step 2: Write a round-trip test**

Append to `src/graph.rs`:
```rust
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_node() -> ExecNode {
        ExecNode {
            id: "n1".into(), kind: NodeKind::Deterministic, capability: vec![],
            capability_ref: Some("pg_query".into()), inputs: vec![], output_schema: json!({"type":"object"}),
            side_effect: SideEffectClass::ReadOnly, resource_claims: vec![],
            timeout: std::time::Duration::from_secs(30), criticality: NodeCriticality::Required,
            requires_approval: None, preconditions: vec![], postconditions: vec![], evaluator_ref: None,
        }
    }

    #[test]
    fn execnode_round_trips_through_json() {
        let n = sample_node();
        let s = serde_json::to_string(&n).unwrap();
        let back: ExecNode = serde_json::from_str(&s).unwrap();
        assert_eq!(n, back);
    }
}
```

- [ ] **Step 3: Run tests**

Run: `cargo test -p interpreter-protocol graph::`
Expected: PASS.

- [ ] **Step 4: Commit**

```bash
git add crates/interpreter-protocol/src/graph.rs
git commit -m "feat(sp-a): protocol graph types (ExecGraph/ExecNode/InputSource)"
```

### Task 1.2: Data envelope + NodeCtx (`data.rs`)

**Files:**
- Modify: `crates/interpreter-protocol/src/data.rs`

- [ ] **Step 1: Write the types (spec §2.2)**

```rust
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrustLevel { Trusted, Untrusted }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaintLabel {
    UntrustedText, PromptInjectionSuspected, Sensitive,
    PersonallyIdentifiable, Secret, ExternalNetwork, UserSupplied,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProvenanceKind { Tool, Model, SubAgent, User }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    pub source_kind: ProvenanceKind,
    pub source_id: String,
    pub produced_at: chrono::DateTime<chrono::Utc>,
    pub content_hash: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DataEnvelope {
    pub value: Value,
    pub provenance: Vec<Provenance>,
    pub trust: TrustLevel,
    pub taint: Vec<TaintLabel>,
    pub content_hash: String,
    pub schema_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NodeCtx {
    pub inputs: BTreeMap<String, DataEnvelope>,
    pub last_error: Option<String>,
}

impl DataEnvelope {
    /// Monotonic trust merge (spec §2.2): any Untrusted input → result Untrusted; taint unions.
    pub fn merge_trust(parts: &[&DataEnvelope]) -> (TrustLevel, Vec<TaintLabel>) {
        let mut trust = TrustLevel::Trusted;
        let mut taint: Vec<TaintLabel> = vec![];
        for p in parts {
            if p.trust == TrustLevel::Untrusted { trust = TrustLevel::Untrusted; }
            for t in &p.taint { if !taint.contains(t) { taint.push(*t); } }
        }
        (trust, taint)
    }
}
```

- [ ] **Step 2: Write the trust-merge test**

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env(trust: TrustLevel, taint: Vec<TaintLabel>) -> DataEnvelope {
        DataEnvelope { value: json!(1), provenance: vec![], trust, taint, content_hash: "x".into(), schema_id: None }
    }

    #[test]
    fn any_untrusted_makes_result_untrusted_and_unions_taint() {
        let a = env(TrustLevel::Trusted, vec![TaintLabel::UserSupplied]);
        let b = env(TrustLevel::Untrusted, vec![TaintLabel::PromptInjectionSuspected]);
        let (trust, taint) = DataEnvelope::merge_trust(&[&a, &b]);
        assert_eq!(trust, TrustLevel::Untrusted);
        assert!(taint.contains(&TaintLabel::UserSupplied) && taint.contains(&TaintLabel::PromptInjectionSuspected));
    }

    #[test]
    fn all_trusted_stays_trusted() {
        let a = env(TrustLevel::Trusted, vec![]);
        assert_eq!(DataEnvelope::merge_trust(&[&a]).0, TrustLevel::Trusted);
    }
}
```

- [ ] **Step 3: Run tests**

Run: `cargo test -p interpreter-protocol data::`
Expected: PASS.

- [ ] **Step 4: Commit**

```bash
git add crates/interpreter-protocol/src/data.rs
git commit -m "feat(sp-a): DataEnvelope + monotonic trust merge + NodeCtx"
```

---

## Phase 2 — Invocation, approval, budget, recovery, run, trace types

### Task 2.1: Invocation types (`invocation.rs`)

**Files:**
- Modify: `crates/interpreter-protocol/src/invocation.rs`

- [ ] **Step 1: Write the types (spec §2.3)**

```rust
use serde::{Deserialize, Serialize};
use serde_json::Value;
use crate::data::DataEnvelope;
use crate::approval::ApprovalSubject;
use crate::run::RunStatusLite;
use crate::graph::ResolvedResourceClaim;
use crate::traits::{CapabilityGrant, ExecutionError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EffectState { None, Prepared, Committed, Unknown }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvocationIdentity {
    pub run_id: String, pub graph_revision: u32, pub node_id: String, pub execution_generation: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutorIdentity {
    Tool { id: String, version: String },
    Model { provider: String, model: String, config_hash: String },
    SubAgent { child_run_id: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PrepareRequest {
    pub run_id: String, pub graph_revision: u32, pub node: crate::graph::ExecNode,
    pub attempt: u32, pub ctx: crate::data::NodeCtx,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreparedInvocation {
    pub identity: InvocationIdentity,
    pub executor: ExecutorIdentity,
    pub normalized_args: Value,
    pub normalized_args_hash: String,
    pub authority: CapabilityGrant,
    pub policy_hash: String,
    pub resource_claims: Vec<ResolvedResourceClaim>,
    pub approval_subject: Option<ApprovalSubject>,
    pub idempotency_key: Option<String>,
    pub prepared_at: chrono::DateTime<chrono::Utc>,
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub policy_epoch: u64,
    pub authority_epoch: u64,
    pub prepared_hash: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum PrepareResult {
    Ready(PreparedInvocation),
    AwaitingApproval { token: String, prepared: PreparedInvocation },
    CapabilityMissing { capability_ref: String, detail: String },
    Denied { reason: String },
    Failed(PrepareError),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrepareError { Transient(String), Permanent(String) }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum NodeOutcome {
    Success(DataEnvelope),
    SchemaViolation { detail: String },
    ExecutionError(ExecutionError),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubAgentExecutionSummary {
    pub child_run_id: String,
    pub status: RunStatusLite,
    pub receipt_ids: Vec<String>,
    pub unresolved_effects: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExecutionReceipt {
    pub invocation_id: String,
    pub executor: ExecutorIdentity,
    pub attempt: u32,
    pub idempotency_key: Option<String>,
    pub effect_state: EffectState,
    pub outcome: NodeOutcome,
    pub sub: Option<SubAgentExecutionSummary>,
}
```

- [ ] **Step 2: Write an EffectState round-trip + a "prepared_hash drift" helper test**

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effect_state_serializes_stably() {
        assert_eq!(serde_json::to_string(&EffectState::Unknown).unwrap(), "\"Unknown\"");
    }

    #[test]
    fn identity_excludes_attempt_by_construction() {
        // attempt lives on PrepareRequest/receipt, NOT on InvocationIdentity (spec §2.3).
        let id = InvocationIdentity { run_id: "r".into(), graph_revision: 1, node_id: "n".into(), execution_generation: 0 };
        let s = serde_json::to_string(&id).unwrap();
        assert!(!s.contains("attempt"));
    }
}
```

- [ ] **Step 3: Run (will fail to compile until 2.2–2.6 types exist)**

Run: `cargo build -p interpreter-protocol`
Expected: FAIL — `approval::ApprovalSubject`, `run::RunStatusLite`, `traits::*` not yet defined. (This is expected; the next tasks define them. If you are executing strictly task-by-task, write minimal stubs in those modules first, then flesh out. To avoid churn, implement Tasks 2.2–2.6 before running.)

- [ ] **Step 4: Commit**

```bash
git add crates/interpreter-protocol/src/invocation.rs
git commit -m "feat(sp-a): invocation/receipt types (two-phase, EffectState, executor identity)"
```

### Task 2.2: Approval types (`approval.rs`)

**Files:**
- Modify: `crates/interpreter-protocol/src/approval.rs`

- [ ] **Step 1: Write the types (spec §2.4)**

```rust
use serde::{Deserialize, Serialize};
use crate::invocation::ExecutorIdentity;
use crate::hash::canonical_hash;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalSubject {
    pub run_id: String,
    pub graph_revision: u32,
    pub node_id: String,
    pub invocation_generation: u32,
    pub executor_fingerprint: String,   // = canonical_hash(ExecutorIdentity)
    pub normalized_args_hash: String,
    pub idempotency_key_hash: Option<String>,
    pub capability_grant_hash: String,
    pub policy_hash: String,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalDecision { Approved, Denied }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalReceipt {
    pub approval_id: String,
    pub subject: ApprovalSubject,
    pub decision: ApprovalDecision,
    pub approver_id: String,
    pub approved_at: chrono::DateTime<chrono::Utc>,
    pub signature: String,
    pub signature_algorithm: String,
    pub key_id: String,
}

/// Fingerprint an executor for approval binding (Tool/Model/SubAgent share one protocol).
pub fn executor_fingerprint(e: &ExecutorIdentity) -> String { canonical_hash(e) }
```

- [ ] **Step 2: Write the fingerprint test**

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_and_subagent_have_distinct_fingerprints() {
        let m = ExecutorIdentity::Model { provider: "local".into(), model: "qwen".into(), config_hash: "h".into() };
        let s = ExecutorIdentity::SubAgent { child_run_id: "c1".into() };
        assert_ne!(executor_fingerprint(&m), executor_fingerprint(&s));
        assert_eq!(executor_fingerprint(&m), executor_fingerprint(&m.clone()));
    }
}
```

- [ ] **Step 3: Commit (build after 2.6)**

```bash
git add crates/interpreter-protocol/src/approval.rs
git commit -m "feat(sp-a): approval subject/receipt + executor fingerprint"
```

### Task 2.3: Budget + termination (`budget.rs`)

Protocol's OWN budget (NOT `control.rs`'s). `consume` is per-action; only `Step` exhaustion is global.

**Files:**
- Modify: `crates/interpreter-protocol/src/budget.rs`

- [ ] **Step 1: Write the failing test**

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consume_decrements_and_reports_local_exhaustion() {
        let mut l = BudgetLedger { step: 5, retrieval: 0, retry: 2, replan: 0 };
        assert_eq!(l.consume(BudgetKind::Retrieval, 1), Err(BudgetExhausted(BudgetKind::Retrieval)));
        assert!(l.consume(BudgetKind::Retry, 1).is_ok());
        assert_eq!(l.retry, 1);
    }

    #[test]
    fn carve_narrows_child_and_deducts_parent_then_settle_returns() {
        let mut parent = BudgetLedger { step: 10, retrieval: 4, retry: 4, replan: 2 };
        let child_req = BudgetLedger { step: 3, retrieval: 1, retry: 1, replan: 0 };
        let child = parent.carve(child_req).unwrap();
        assert_eq!(parent.step, 7);
        parent.settle(BudgetLedger { step: 2, retrieval: 1, retry: 0, replan: 0 }); // child returned remainder
        assert_eq!(parent.step, 9);
        let _ = child;
    }

    #[test]
    fn carve_rejects_when_child_exceeds_parent() {
        let mut parent = BudgetLedger { step: 1, retrieval: 0, retry: 0, replan: 0 };
        assert!(parent.carve(BudgetLedger { step: 2, retrieval: 0, retry: 0, replan: 0 }).is_err());
    }
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p interpreter-protocol budget::`
Expected: FAIL — types not defined.

- [ ] **Step 3: Implement**

```rust
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BudgetKind { Step, Retrieval, Retry, Replan }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BudgetExhausted(pub BudgetKind);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetLedger { pub step: u32, pub retrieval: u32, pub retry: u32, pub replan: u32 }

impl BudgetLedger {
    fn slot(&mut self, k: BudgetKind) -> &mut u32 {
        match k { BudgetKind::Step => &mut self.step, BudgetKind::Retrieval => &mut self.retrieval,
                  BudgetKind::Retry => &mut self.retry, BudgetKind::Replan => &mut self.replan }
    }
    fn get(&self, k: BudgetKind) -> u32 {
        match k { BudgetKind::Step => self.step, BudgetKind::Retrieval => self.retrieval,
                  BudgetKind::Retry => self.retry, BudgetKind::Replan => self.replan }
    }
    /// Local check at the point of use; only the caller decides whether Step exhaustion is global.
    pub fn consume(&mut self, kind: BudgetKind, amount: u32) -> Result<(), BudgetExhausted> {
        let s = self.slot(kind);
        *s = s.checked_sub(amount).ok_or(BudgetExhausted(kind))?;
        Ok(())
    }
    /// Carve a child budget that is monotonically narrower; deduct from parent (fail-closed on overflow).
    pub fn carve(&mut self, child: BudgetLedger) -> Result<BudgetLedger, BudgetExhausted> {
        for k in [BudgetKind::Step, BudgetKind::Retrieval, BudgetKind::Retry, BudgetKind::Replan] {
            if child.get(k) > self.get(k) { return Err(BudgetExhausted(k)); }
        }
        self.step -= child.step; self.retrieval -= child.retrieval;
        self.retry -= child.retry; self.replan -= child.replan;
        Ok(child)
    }
    /// Return a child's unused remainder. Unconditional add; crash safety relies on settle NOT being
    /// called on crash (carve already deducted) — do NOT add a crash branch here (spec §2.5).
    pub fn settle(&mut self, child_remaining: BudgetLedger) {
        self.step += child_remaining.step; self.retrieval += child_remaining.retrieval;
        self.retry += child_remaining.retry; self.replan += child_remaining.replan;
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Termination { StepExhausted, ApprovalDenied, Unrecoverable(String) }
```

- [ ] **Step 4: Run to verify it passes**

Run: `cargo test -p interpreter-protocol budget::`
Expected: PASS (3 tests).

- [ ] **Step 5: Commit**

```bash
git add crates/interpreter-protocol/src/budget.rs
git commit -m "feat(sp-a): protocol BudgetLedger consume/carve/settle + Termination"
```

### Task 2.4: Recovery types (`recovery.rs`)

**Files:**
- Modify: `crates/interpreter-protocol/src/recovery.rs`

- [ ] **Step 1: Write the types (spec §2.5)**

```rust
use serde::{Deserialize, Serialize};
use std::time::Duration;
use crate::budget::Termination;
use crate::graph::ExecNode;
use crate::invocation::ExecutionReceipt;
use crate::traits::{ExecutionError, ResolvedTool, GraphError};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum FailureClass {
    SchemaViolation(String),
    ToolError(ExecutionError),
    CapabilityMissing,
    InsufficientEvidence(String),
    PreconditionFailed(String),
    PostconditionFailed(String),
    GraphInvalid(GraphError),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StepEvidence { pub node_id: String, pub output_hash: String }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Verdict { Pass(StepEvidence), NeedsRecovery(FailureClass), Block, Terminate(Termination) }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum RecoveryAction {
    RetrySameNode { #[serde(with = "crate::graph::dur_secs")] delay: Duration, reuse_idempotency_key: bool },
    QueryInvocationStatus { invocation_id: String },
    CommitPrepared { invocation_id: String },
    RollbackPrepared { invocation_id: String },
    Compensate { invocation_id: String, compensation_ref: String },
    RequestHumanDecision { reason: String },
    ResolveAlternative,
    Reretrieve,
    Terminate(Termination),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecoveryOperationKind { QueryStatus, CommitPrepared, RollbackPrepared, Compensate }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecoveryInvocation { pub parent_invocation_id: String, pub kind: RecoveryOperationKind, pub capability_ref: String }

pub struct RecoveryContext<'a> {
    pub node: &'a ExecNode,
    pub attempt: u32,
    pub failure: &'a FailureClass,
    pub receipt: Option<&'a ExecutionReceipt>,
    pub alternatives: &'a [ResolvedTool],
    pub history: &'a [RecoveryAction],
    pub graph_revision: u32,
    pub is_required_output: bool,
}
```

- [ ] **Step 2: Commit (build after 2.6)**

```bash
git add crates/interpreter-protocol/src/recovery.rs
git commit -m "feat(sp-a): recovery types (FailureClass/Verdict/RecoveryAction/Context)"
```

### Task 2.5: Run + trace types (`run.rs`, `trace.rs`)

**Files:**
- Modify: `crates/interpreter-protocol/src/run.rs`
- Modify: `crates/interpreter-protocol/src/trace.rs`

- [ ] **Step 1: Write `run.rs` (spec §2.5 run-to-quiescence)**

```rust
use serde::{Deserialize, Serialize};
use crate::budget::Termination;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplayMode { TraceReplay, ReExecution }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum HumanRequest {
    Approval { token: String },
    Decision { invocation_id: String, reason: String },
}

/// start/resume run until a quiescence point. Running is never a return value.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum QuiescentRunStatus {
    Completed,
    WaitingForHuman { requests: Vec<HumanRequest> },
    PartiallyCompleted,
    Failed(Termination),
    Cancelled,
}

/// Lightweight status for embedding inside receipts/summaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStatusLite { Running, Completed, PartiallyCompleted, Failed, Cancelled }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum CancelResult { Cancelled, AlreadyTerminal(QuiescentRunStatus) }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunRequest {
    pub run_id: String,
    pub skill_id: String,
    pub task_spec: crate::traits::TaskSpec,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExternalEvent {
    pub approval: Option<crate::approval::ApprovalReceipt>,
    pub human_decision: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunSnapshot {
    pub run_id: String,
    pub revision: u32,
    pub node_states: Vec<(String, crate::graph::NodeState)>,
    pub policy_epoch: u64,
    pub authority_epoch: u64,
}
```

- [ ] **Step 2: Write `trace.rs` (spec §2.6 + §4 WAL events, redacted)**

```rust
use serde::{Deserialize, Serialize};
use crate::approval::{ApprovalReceipt, ApprovalSubject};
use crate::invocation::{ExecutionReceipt, ExecutorIdentity, InvocationIdentity};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecisionPhase { Schedule, Evaluate, Recover, Terminate }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LogicalOrder {
    pub graph_revision: u32, pub topo_rank: u32, pub node_id: String, pub attempt: u32, pub phase: DecisionPhase,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum DecisionKind { Scheduled(String), Passed(String), Recovered(String), Terminated, Blocked(String) }

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ExecEvent { Started, Finished }

/// Redacted digest of a PreparedInvocation for audit — never stores raw args/secrets (spec §2.6/§4).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PreparedInvocationDigest {
    pub identity: InvocationIdentity,
    pub executor: ExecutorIdentity,
    pub normalized_args_hash: String,
    pub prepared_hash: String,
    pub resource_keys: Vec<String>,
    pub approval_subject: Option<ApprovalSubject>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum TraceEvent {
    InvocationPrepared(PreparedInvocationDigest),
    InvocationStarted { invocation_id: String },
    InvocationFinished(ExecutionReceipt),
    Decision(DecisionKind),
    ApprovalRequested(ApprovalSubject),
    ApprovalResolved(ApprovalReceipt),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TraceEnvelope {
    pub run_id: String,
    pub commit_seq: u64,        // monotonic per run
    pub at: chrono::DateTime<chrono::Utc>,
    pub logical_order: Option<LogicalOrder>,
    pub event: TraceEvent,
}
```

- [ ] **Step 3: Commit (build after 2.6)**

```bash
git add crates/interpreter-protocol/src/run.rs crates/interpreter-protocol/src/trace.rs
git commit -m "feat(sp-a): run-to-quiescence + redacted trace types"
```

### Task 2.6: Support types + traits (`traits.rs`) — make the crate compile

**Files:**
- Modify: `crates/interpreter-protocol/src/traits.rs`

- [ ] **Step 1: Write support types + the 8 traits (spec §2.6)**

```rust
use serde::{Deserialize, Serialize};
use async_trait::async_trait;
use serde_json::Value;
use crate::graph::ExecGraph;
use crate::invocation::{PrepareRequest, PreparedInvocation, PrepareResult, ExecutionReceipt};
use crate::recovery::{RecoveryContext, RecoveryAction, Verdict};
use crate::budget::BudgetLedger;
use crate::run::{RunRequest, ExternalEvent, QuiescentRunStatus, CancelResult, RunSnapshot};
use crate::graph::ExecNode;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityGrant { pub axes: Vec<agent_runtime::intent::CapabilityAxis>, pub tools: Vec<String> }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityEnvelope { pub grant: CapabilityGrant, pub policy_epoch: u64, pub authority_epoch: u64 }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedTool { pub id: String, pub version: String, pub supports_status_query: bool }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutionError { Transient(String), Permanent(String) }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSpec { pub goal: String, pub inputs: Value }

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompileError { MissingStep(String), Invalid(String) }
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GraphError { Cycle, DanglingInput(String), SemanticNotPure(String), CriticalityViolation(String) }
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransitionError { BaseMismatch, MutatesDone(String), DeletesCommitted(String), RevivesBlocked(String) }
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolicyError { ExpandsAuthority(String), ExpandsBudget, InvalidatesApproval(String) }

pub trait SkillCompiler {  // sync: no I/O
    fn compile(&self, skill: &agent_runtime::skill::SkillManifest, task: &TaskSpec) -> Result<ExecGraph, CompileError>;
}

#[async_trait]
pub trait NodeExecutor {
    async fn prepare(&self, req: &PrepareRequest) -> PrepareResult;
    async fn revalidate(&self, inv: &PreparedInvocation) -> Result<(), PrepareResult>;
    async fn execute(&self, inv: &PreparedInvocation) -> ExecutionReceipt;
}

pub trait Evaluator { fn evaluate(&self, node: &ExecNode, receipt: &ExecutionReceipt) -> Verdict; }

pub trait RecoveryManager { fn recover(&self, ctx: &RecoveryContext, ledger: &mut BudgetLedger) -> RecoveryAction; }

#[async_trait]
pub trait Interpreter {
    async fn start(&self, req: RunRequest) -> QuiescentRunStatus;
    async fn resume(&self, run_id: &str, ev: ExternalEvent) -> QuiescentRunStatus;
    async fn cancel(&self, run_id: &str) -> CancelResult;
    async fn status(&self, run_id: &str) -> RunSnapshot;
}

pub trait GraphValidator { fn validate_structure(&self, g: &ExecGraph) -> Result<(), GraphError>; }
pub trait GraphTransitionValidator { fn validate_transition(&self, cur: &RunSnapshot, cand: &ExecGraph) -> Result<(), TransitionError>; }
pub trait PolicyValidator { fn validate_authority_delta(&self, cur: &AuthorityEnvelope, cand: &ExecGraph) -> Result<(), PolicyError>; }
```

- [ ] **Step 2: Build the whole protocol crate**

Run: `cargo build -p interpreter-protocol`
Expected: success (all modules resolve).

- [ ] **Step 3: Run all protocol tests**

Run: `cargo test -p interpreter-protocol`
Expected: PASS (hash, graph, data, invocation, approval, budget tests).

- [ ] **Step 4: Commit**

```bash
git add crates/interpreter-protocol/src/traits.rs
git commit -m "feat(sp-a): protocol traits + support types; crate compiles"
```

---

## Phase 3 — Runtime scaffold + SkillCompiler + validators

### Task 3.1: Scaffold `interpreter-runtime`

**Files:**
- Create: `crates/interpreter-runtime/Cargo.toml`
- Create: `crates/interpreter-runtime/src/lib.rs`

- [ ] **Step 1: Write `Cargo.toml`**

```toml
[package]
name = "interpreter-runtime"
version = "0.1.0"
edition = "2021"

[dependencies]
interpreter-protocol = { path = "../interpreter-protocol" }
agent-runtime = { path = "../agent-runtime" }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
chrono = { version = "0.4", features = ["serde"] }
blake3 = "1"
rusqlite = { version = "0.31", features = ["bundled"] }
async-trait = "0.1"
tokio = { version = "1", features = ["rt", "macros", "sync", "time"] }

[dev-dependencies]
tokio = { version = "1", features = ["rt", "rt-multi-thread", "macros", "time"] }
```

- [ ] **Step 2: Write `src/lib.rs`**

```rust
//! interpreter-runtime — SP-A spine implementation over interpreter-protocol.
pub mod compiler;
pub mod validate;
pub mod store;
pub mod locks;
pub mod executor;
pub mod approval;
pub mod evaluator;
pub mod recovery;
pub mod interpreter;
```

- [ ] **Step 3: Create empty module files** (each containing `// filled in by later tasks`).

- [ ] **Step 4: Build**

Run: `cargo build -p interpreter-runtime`
Expected: success.

- [ ] **Step 5: Commit**

```bash
git add crates/interpreter-runtime
git commit -m "feat(sp-a): scaffold interpreter-runtime crate"
```

### Task 3.2: StructureValidator with criticality rule (`validate.rs`)

**Files:**
- Modify: `crates/interpreter-runtime/src/validate.rs`

- [ ] **Step 1: Write the failing tests**

```rust
use interpreter_protocol::graph::*;
use interpreter_protocol::traits::{GraphValidator, GraphError};
use serde_json::json;

pub struct StructureValidator;

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, kind: NodeKind, se: SideEffectClass, crit: NodeCriticality, inputs: Vec<InputBinding>) -> ExecNode {
        ExecNode {
            id: id.into(), kind, capability: vec![], capability_ref: None, inputs,
            output_schema: json!({}), side_effect: se, resource_claims: vec![],
            timeout: std::time::Duration::from_secs(1), criticality: crit,
            requires_approval: None, preconditions: vec![], postconditions: vec![], evaluator_ref: None,
        }
    }
    fn graph(nodes: Vec<ExecNode>) -> ExecGraph {
        ExecGraph { graph_id: "g".into(), revision: 1, protocol_version: "1".into(),
            compiler_version: "1".into(), task_spec_hash: "h".into(), skill_id: "s".into(),
            skill_checksum: "c".into(), nodes }
    }
    fn req_input_from(node_id: &str) -> InputBinding {
        InputBinding { source: InputSource::Node { node_id: node_id.into(), json_pointer: "/x".into() },
            as_param: "x".into(), required: true, default: None }
    }

    #[test]
    fn rejects_semantic_with_side_effect() {
        let g = graph(vec![node("a", NodeKind::Semantic, SideEffectClass::Reversible, NodeCriticality::Optional, vec![])]);
        assert_eq!(StructureValidator.validate_structure(&g), Err(GraphError::SemanticNotPure("a".into())));
    }

    #[test]
    fn rejects_required_input_depending_on_optional_upstream() {
        let g = graph(vec![
            node("up", NodeKind::Deterministic, SideEffectClass::ReadOnly, NodeCriticality::Optional, vec![]),
            node("down", NodeKind::Deterministic, SideEffectClass::ReadOnly, NodeCriticality::Required, vec![req_input_from("up")]),
        ]);
        assert!(matches!(StructureValidator.validate_structure(&g), Err(GraphError::CriticalityViolation(_))));
    }

    #[test]
    fn allows_optional_dep_when_binding_has_default() {
        let opt_with_default = InputBinding { source: InputSource::Node { node_id: "up".into(), json_pointer: "/x".into() },
            as_param: "x".into(), required: false, default: Some(json!(0)) };
        let g = graph(vec![
            node("up", NodeKind::Deterministic, SideEffectClass::ReadOnly, NodeCriticality::Optional, vec![]),
            node("down", NodeKind::Deterministic, SideEffectClass::ReadOnly, NodeCriticality::Required, vec![opt_with_default]),
        ]);
        assert_eq!(StructureValidator.validate_structure(&g), Ok(()));
    }

    #[test]
    fn rejects_dangling_input() {
        let g = graph(vec![node("down", NodeKind::Deterministic, SideEffectClass::ReadOnly, NodeCriticality::Required, vec![req_input_from("missing")])]);
        assert!(matches!(StructureValidator.validate_structure(&g), Err(GraphError::DanglingInput(_))));
    }
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p interpreter-runtime validate::`
Expected: FAIL — `validate_structure` unimplemented.

- [ ] **Step 3: Implement**

```rust
// replace the `pub struct StructureValidator;` line region with the impl below (keep the struct).
use std::collections::HashMap;

impl GraphValidator for StructureValidator {
    fn validate_structure(&self, g: &ExecGraph) -> Result<(), GraphError> {
        let ids: HashMap<&str, &ExecNode> = g.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        for n in &g.nodes {
            if n.kind == NodeKind::Semantic && n.side_effect != SideEffectClass::Pure {
                return Err(GraphError::SemanticNotPure(n.id.clone()));
            }
            for b in &n.inputs {
                if let InputSource::Node { node_id, .. } = &b.source {
                    let up = ids.get(node_id.as_str()).ok_or_else(|| GraphError::DanglingInput(b.as_param.clone()))?;
                    let binding_is_required = b.required && b.default.is_none();
                    if n.criticality == NodeCriticality::Required && binding_is_required
                        && up.criticality == NodeCriticality::Optional {
                        return Err(GraphError::CriticalityViolation(format!("{} requires optional {}", n.id, node_id)));
                    }
                }
            }
        }
        detect_cycle(g).map_err(|_| GraphError::Cycle)
    }
}

fn detect_cycle(g: &ExecGraph) -> Result<(), ()> {
    use std::collections::{HashMap, HashSet};
    let mut deps: HashMap<&str, Vec<&str>> = HashMap::new();
    for n in &g.nodes {
        let e = deps.entry(n.id.as_str()).or_default();
        for b in &n.inputs {
            if let InputSource::Node { node_id, .. } = &b.source { e.push(node_id.as_str()); }
        }
    }
    let mut state: HashMap<&str, u8> = HashMap::new(); // 0=unseen,1=on-stack,2=done
    fn dfs<'a>(id: &'a str, deps: &HashMap<&'a str, Vec<&'a str>>, state: &mut HashMap<&'a str, u8>) -> Result<(), ()> {
        match state.get(id) { Some(2) => return Ok(()), Some(1) => return Err(()), _ => {} }
        state.insert(id, 1);
        if let Some(ds) = deps.get(id) { for d in ds { if deps.contains_key(d) { dfs(d, deps, state)?; } } }
        state.insert(id, 2); Ok(())
    }
    let keys: HashSet<&str> = deps.keys().copied().collect();
    for id in keys { dfs(id, &deps, &mut state)?; }
    Ok(())
}
```

- [ ] **Step 4: Run to verify it passes**

Run: `cargo test -p interpreter-runtime validate::`
Expected: PASS (4 tests).

- [ ] **Step 5: Commit**

```bash
git add crates/interpreter-runtime/src/validate.rs
git commit -m "feat(sp-a): StructureValidator (semantic-pure, criticality, dangling, cycle)"
```

### Task 3.3: Transition + Authority validators (`validate.rs`)

**Files:**
- Modify: `crates/interpreter-runtime/src/validate.rs`

- [ ] **Step 1: Write failing tests**

```rust
#[cfg(test)]
mod transition_tests {
    use super::*;
    use interpreter_protocol::traits::*;
    use interpreter_protocol::run::RunSnapshot;

    fn snapshot(states: Vec<(&str, NodeState)>, epoch: u64) -> RunSnapshot {
        RunSnapshot { run_id: "r".into(), revision: 1,
            node_states: states.into_iter().map(|(a,b)|(a.to_string(),b)).collect(),
            policy_epoch: epoch, authority_epoch: epoch }
    }
    fn graph_rev(rev: u32, nodes: Vec<ExecNode>) -> ExecGraph {
        ExecGraph { graph_id: "g".into(), revision: rev, protocol_version: "1".into(),
            compiler_version: "1".into(), task_spec_hash: "h".into(), skill_id: "s".into(), skill_checksum: "c".into(), nodes }
    }

    #[test]
    fn transition_rejects_mutating_done_node() {
        let cur = snapshot(vec![("a", NodeState::Done)], 0);
        let cand = graph_rev(2, vec![]); // 'a' removed/changed while Done
        assert!(matches!(TransitionValidator.validate_transition(&cur, &cand), Err(TransitionError::MutatesDone(_))));
    }

    #[test]
    fn authority_rejects_budget_expansion_marker() {
        let cur = AuthorityEnvelope { grant: CapabilityGrant { axes: vec![], tools: vec![] }, policy_epoch: 1, authority_epoch: 1 };
        // candidate graph carrying a node that requests a tool not in the grant → ExpandsAuthority
        let n = ExecNode { id:"x".into(), kind:NodeKind::Deterministic, capability:vec![], capability_ref:Some("new_tool".into()),
            inputs:vec![], output_schema: serde_json::json!({}), side_effect:SideEffectClass::ReadOnly, resource_claims:vec![],
            timeout: std::time::Duration::from_secs(1), criticality:NodeCriticality::Optional, requires_approval:None,
            preconditions:vec![], postconditions:vec![], evaluator_ref:None };
        let cand = graph_rev(2, vec![n]);
        assert!(matches!(AuthorityValidator.validate_authority_delta(&cur, &cand), Err(PolicyError::ExpandsAuthority(_))));
    }
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p interpreter-runtime validate::transition`
Expected: FAIL — validators unimplemented.

- [ ] **Step 3: Implement**

```rust
use interpreter_protocol::traits::{GraphTransitionValidator, GraphValidator as _, AuthorityEnvelope,
    PolicyValidator, TransitionError, PolicyError};
use interpreter_protocol::run::RunSnapshot;

pub struct TransitionValidator;
pub struct AuthorityValidator;

impl GraphTransitionValidator for TransitionValidator {
    fn validate_transition(&self, cur: &RunSnapshot, cand: &ExecGraph) -> Result<(), TransitionError> {
        if cand.revision <= cur.revision { return Err(TransitionError::BaseMismatch); }
        let cand_ids: std::collections::HashSet<&str> = cand.nodes.iter().map(|n| n.id.as_str()).collect();
        for (id, st) in &cur.node_states {
            if matches!(st, NodeState::Done) && !cand_ids.contains(id.as_str()) {
                return Err(TransitionError::MutatesDone(id.clone()));
            }
            if matches!(st, NodeState::Blocked) && cand_ids.contains(id.as_str()) {
                // re-activation of a blocked node must be explicit; reject by default
                // (allowed only via a dedicated unblock path, out of v1 scope)
            }
        }
        Ok(())
    }
}

impl PolicyValidator for AuthorityValidator {
    fn validate_authority_delta(&self, cur: &AuthorityEnvelope, cand: &ExecGraph) -> Result<(), PolicyError> {
        for n in &cand.nodes {
            if let Some(tool) = &n.capability_ref {
                if !cur.grant.tools.contains(tool) {
                    return Err(PolicyError::ExpandsAuthority(tool.clone()));
                }
            }
        }
        Ok(())
    }
}
```

- [ ] **Step 4: Run**

Run: `cargo test -p interpreter-runtime validate::`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/interpreter-runtime/src/validate.rs
git commit -m "feat(sp-a): transition + authority-delta validators"
```

### Task 3.4: DefaultSkillCompiler (`compiler.rs`)

Compiles `SkillManifest.steps` into an `ExecGraph`. NOTE: `SkillManifest` must gain a `steps: Vec<SkillStep>` field (spec §2.6). If `skill.rs` does not yet have `steps`, add it as part of this task (and include in `compute_checksum`).

**Files:**
- Modify: `crates/agent-runtime/src/skill.rs` (add `SkillStep` + `steps` field + checksum coverage)
- Modify: `crates/interpreter-runtime/src/compiler.rs`

- [ ] **Step 1: Add `SkillStep` + `steps` to `skill.rs`**

In `crates/agent-runtime/src/skill.rs`, add:
```rust
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SkillStep {
    pub id: String,
    pub kind: String,                 // "Deterministic" | "Semantic" | "SubAgent"
    pub capability_ref: Option<String>,
    pub capability_axes: Vec<crate::intent::CapabilityAxis>,
    pub side_effect: String,          // "Pure"|"ReadOnly"|"Reversible"|"Irreversible"
    pub timeout_secs: u64,
    pub requires_approval: bool,
}
```
Add `pub steps: Vec<SkillStep>,` to `SkillManifest` (with `#[serde(default)]`). In `compute_checksum`, fold each step's `id`, `kind`, `capability_ref`, `capability_axes`, `side_effect`, `requires_approval` into the hash (mirroring the existing field handling). Add a test asserting tampering with a step's `kind` changes the checksum.

- [ ] **Step 2: Run the existing skill tests + new one**

Run: `cargo test -p agent-runtime skill::`
Expected: PASS including a new `steps_covered_by_checksum` test.

- [ ] **Step 3: Write the compiler failing test**

```rust
// crates/interpreter-runtime/src/compiler.rs
use interpreter_protocol::graph::*;
use interpreter_protocol::traits::*;
use agent_runtime::skill::{SkillManifest, SkillStep};

pub struct DefaultSkillCompiler { pub compiler_version: String }

#[cfg(test)]
mod tests {
    use super::*;
    use agent_runtime::intent::CapabilityAxis;

    fn manifest_with_step(kind: &str, se: &str) -> SkillManifest {
        let mut m = SkillManifest {
            id: "skill1".into(), version: "1".into(), checksum: String::new(),
            requested_tools: vec!["pg_query".into()], capability_axes: vec![CapabilityAxis::Read],
            retrieval_doc: String::new(),
            steps: vec![SkillStep { id: "s1".into(), kind: kind.into(), capability_ref: Some("pg_query".into()),
                capability_axes: vec![CapabilityAxis::Read], side_effect: se.into(), timeout_secs: 10, requires_approval: false }],
        };
        m.checksum = agent_runtime::skill::compute_checksum(&m);
        m
    }

    #[test]
    fn compiles_steps_into_nodes_with_fixed_kind() {
        let c = DefaultSkillCompiler { compiler_version: "test".into() };
        let task = TaskSpec { goal: "g".into(), inputs: serde_json::json!({}) };
        let g = c.compile(&manifest_with_step("Deterministic", "ReadOnly"), &task).unwrap();
        assert_eq!(g.nodes.len(), 1);
        assert_eq!(g.nodes[0].kind, NodeKind::Deterministic);
        assert_eq!(g.skill_checksum, manifest_with_step("Deterministic", "ReadOnly").checksum);
    }

    #[test]
    fn rejects_unknown_kind() {
        let c = DefaultSkillCompiler { compiler_version: "test".into() };
        let task = TaskSpec { goal: "g".into(), inputs: serde_json::json!({}) };
        assert!(c.compile(&manifest_with_step("Bogus", "ReadOnly"), &task).is_err());
    }
}
```

- [ ] **Step 4: Run to verify it fails**

Run: `cargo test -p interpreter-runtime compiler::`
Expected: FAIL — `compile` unimplemented.

- [ ] **Step 5: Implement the compiler**

```rust
use interpreter_protocol::hash::canonical_hash;

fn parse_kind(s: &str) -> Result<NodeKind, CompileError> {
    match s { "Deterministic" => Ok(NodeKind::Deterministic), "Semantic" => Ok(NodeKind::Semantic),
        "SubAgent" => Ok(NodeKind::SubAgent), other => Err(CompileError::Invalid(format!("kind {other}"))) }
}
fn parse_se(s: &str) -> Result<SideEffectClass, CompileError> {
    match s { "Pure" => Ok(SideEffectClass::Pure), "ReadOnly" => Ok(SideEffectClass::ReadOnly),
        "Reversible" => Ok(SideEffectClass::Reversible), "Irreversible" => Ok(SideEffectClass::Irreversible),
        other => Err(CompileError::Invalid(format!("side_effect {other}"))) }
}

impl SkillCompiler for DefaultSkillCompiler {
    fn compile(&self, skill: &SkillManifest, task: &TaskSpec) -> Result<ExecGraph, CompileError> {
        if skill.steps.is_empty() { return Err(CompileError::MissingStep("no steps".into())); }
        let mut nodes = Vec::new();
        for step in &skill.steps {
            let kind = parse_kind(&step.kind)?;
            let side_effect = parse_se(&step.side_effect)?;
            nodes.push(ExecNode {
                id: step.id.clone(), kind, capability: step.capability_axes.clone(),
                capability_ref: step.capability_ref.clone(), inputs: vec![],
                output_schema: serde_json::json!({"type":"object"}), side_effect,
                resource_claims: vec![], timeout: std::time::Duration::from_secs(step.timeout_secs),
                criticality: NodeCriticality::Required,
                requires_approval: if step.requires_approval {
                    Some(ApprovalPolicy { reason: "skill-declared".into(), mode: ApprovalMode::OncePerInvocation,
                        min_risk: RiskLevel::Medium, ttl_secs: 3600 })
                } else { None },
                preconditions: vec![], postconditions: vec![], evaluator_ref: None,
            });
        }
        Ok(ExecGraph {
            graph_id: format!("{}-{}", skill.id, skill.checksum),
            revision: 1,
            protocol_version: "sp-a-v1".into(),
            compiler_version: self.compiler_version.clone(),
            task_spec_hash: canonical_hash(task),
            skill_id: skill.id.clone(), skill_checksum: skill.checksum.clone(), nodes,
        })
    }
}
```

- [ ] **Step 6: Run + commit**

Run: `cargo test -p interpreter-runtime compiler::` → PASS
```bash
git add crates/agent-runtime/src/skill.rs crates/interpreter-runtime/src/compiler.rs
git commit -m "feat(sp-a): SkillStep on manifest + DefaultSkillCompiler (kind fixed at compile)"
```

---

## Phase 4 — Write-ahead store (SQLite, two transactions)

The store is the heart of crash safety (spec §4). One SQLite DB per run-store. Table `trace(run_id, commit_seq, at, payload)` with PRIMARY KEY `(run_id, commit_seq)` makes append atomic and `commit_seq` monotonic per run. Node state + budget live in tables updated inside the SAME transaction as the trace append.

### Task 4.1: SqliteRunStore schema + monotonic append

**Files:**
- Modify: `crates/interpreter-runtime/src/store.rs`

- [ ] **Step 1: Write the failing test**

```rust
use interpreter_protocol::trace::*;

pub struct SqliteRunStore { conn: rusqlite::Connection }

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> SqliteRunStore { SqliteRunStore::open_in_memory().unwrap() }

    #[test]
    fn append_assigns_monotonic_commit_seq_per_run() {
        let s = store();
        let a = s.append_event("r1", TraceEvent::InvocationStarted { invocation_id: "i1".into() }, None).unwrap();
        let b = s.append_event("r1", TraceEvent::InvocationStarted { invocation_id: "i2".into() }, None).unwrap();
        assert_eq!(a, 0); assert_eq!(b, 1);
        let c = s.append_event("r2", TraceEvent::InvocationStarted { invocation_id: "i3".into() }, None).unwrap();
        assert_eq!(c, 0); // separate run has its own sequence
    }

    #[test]
    fn events_read_back_in_commit_order() {
        let s = store();
        s.append_event("r1", TraceEvent::InvocationStarted { invocation_id: "i1".into() }, None).unwrap();
        s.append_event("r1", TraceEvent::Decision(DecisionKind::Terminated), None).unwrap();
        let evs = s.read_trace("r1").unwrap();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].commit_seq, 0);
        assert!(matches!(evs[1].event, TraceEvent::Decision(_)));
    }
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p interpreter-runtime store::`
Expected: FAIL — methods unimplemented.

- [ ] **Step 3: Implement schema + append + read**

```rust
use rusqlite::{Connection, params};
use interpreter_protocol::trace::{TraceEnvelope, TraceEvent, LogicalOrder};

impl SqliteRunStore {
    pub fn open_in_memory() -> rusqlite::Result<Self> { Self::init(Connection::open_in_memory()?) }
    pub fn open(path: &str) -> rusqlite::Result<Self> { Self::init(Connection::open(path)?) }

    fn init(conn: Connection) -> rusqlite::Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS trace(
                run_id TEXT NOT NULL, commit_seq INTEGER NOT NULL, at TEXT NOT NULL,
                logical TEXT, payload TEXT NOT NULL, PRIMARY KEY(run_id, commit_seq));
             CREATE TABLE IF NOT EXISTS node_state(
                run_id TEXT NOT NULL, node_id TEXT NOT NULL, state TEXT NOT NULL, PRIMARY KEY(run_id, node_id));
             CREATE TABLE IF NOT EXISTS budget(
                run_id TEXT PRIMARY KEY, step INTEGER, retrieval INTEGER, retry INTEGER, replan INTEGER);
             CREATE TABLE IF NOT EXISTS run_meta(
                run_id TEXT PRIMARY KEY, next_seq INTEGER NOT NULL, policy_epoch INTEGER, authority_epoch INTEGER);")?;
        Ok(Self { conn })
    }

    fn next_seq(tx: &rusqlite::Transaction, run_id: &str) -> rusqlite::Result<u64> {
        tx.execute("INSERT OR IGNORE INTO run_meta(run_id,next_seq,policy_epoch,authority_epoch) VALUES(?1,0,0,0)", params![run_id])?;
        let seq: u64 = tx.query_row("SELECT next_seq FROM run_meta WHERE run_id=?1", params![run_id], |r| r.get(0))?;
        tx.execute("UPDATE run_meta SET next_seq=?2 WHERE run_id=?1", params![run_id, seq + 1])?;
        Ok(seq)
    }

    pub fn append_event(&self, run_id: &str, event: TraceEvent, logical: Option<LogicalOrder>) -> rusqlite::Result<u64> {
        let tx = self.conn.unchecked_transaction()?;
        let seq = Self::next_seq(&tx, run_id)?;
        tx.execute("INSERT INTO trace(run_id,commit_seq,at,logical,payload) VALUES(?1,?2,?3,?4,?5)",
            params![run_id, seq, chrono::Utc::now().to_rfc3339(),
                logical.as_ref().map(|l| serde_json::to_string(l).unwrap()),
                serde_json::to_string(&event).unwrap()])?;
        tx.commit()?;
        Ok(seq)
    }

    pub fn read_trace(&self, run_id: &str) -> rusqlite::Result<Vec<TraceEnvelope>> {
        let mut stmt = self.conn.prepare("SELECT commit_seq,at,logical,payload FROM trace WHERE run_id=?1 ORDER BY commit_seq")?;
        let rows = stmt.query_map(params![run_id], |r| {
            let seq: u64 = r.get(0)?; let at: String = r.get(1)?;
            let logical: Option<String> = r.get(2)?; let payload: String = r.get(3)?;
            Ok(TraceEnvelope { run_id: run_id.into(), commit_seq: seq,
                at: chrono::DateTime::parse_from_rfc3339(&at).unwrap().with_timezone(&chrono::Utc),
                logical_order: logical.map(|s| serde_json::from_str(&s).unwrap()),
                event: serde_json::from_str(&payload).unwrap() })
        })?;
        rows.collect()
    }
}
```

- [ ] **Step 4: Run + commit**

Run: `cargo test -p interpreter-runtime store::` → PASS
```bash
git add crates/interpreter-runtime/src/store.rs
git commit -m "feat(sp-a): SqliteRunStore schema + monotonic per-run commit_seq trace"
```

### Task 4.2: Two-transaction commit + crash-window recovery scan

**Files:**
- Modify: `crates/interpreter-runtime/src/store.rs`

- [ ] **Step 1: Write the failing tests**

```rust
#[cfg(test)]
mod wal_tests {
    use super::*;
    use interpreter_protocol::graph::{SideEffectClass, NodeState};
    use interpreter_protocol::invocation::{EffectState, ExecutionReceipt, ExecutorIdentity, NodeOutcome};

    fn sample_receipt(inv: &str) -> ExecutionReceipt {
        ExecutionReceipt { invocation_id: inv.into(), executor: ExecutorIdentity::Tool { id:"t".into(), version:"1".into() },
            attempt:1, idempotency_key:None, effect_state: EffectState::Committed,
            outcome: NodeOutcome::SchemaViolation { detail:"x".into() }, sub:None }
    }

    #[test]
    fn tx1_records_started_and_running_and_spends_step() {
        let s = SqliteRunStore::open_in_memory().unwrap();
        s.seed_budget("r1", 5, 0, 0, 0).unwrap();
        s.tx_pre_execute("r1", "n1", "inv1").unwrap();
        assert_eq!(s.node_state("r1", "n1").unwrap(), Some(NodeState::Running));
        assert_eq!(s.budget_step("r1").unwrap(), 4);
        let evs = s.read_trace("r1").unwrap();
        assert!(evs.iter().any(|e| matches!(&e.event, TraceEvent::InvocationStarted { invocation_id } if invocation_id=="inv1")));
    }

    #[test]
    fn crash_window_started_without_finished_is_unknown_for_write_nodes() {
        let s = SqliteRunStore::open_in_memory().unwrap();
        s.seed_budget("r1", 5, 0, 0, 0).unwrap();
        s.tx_pre_execute("r1", "n1", "inv1").unwrap();
        assert_eq!(s.recover_effect_state("r1", "inv1", SideEffectClass::Irreversible).unwrap(), EffectState::Unknown);
        assert_eq!(s.recover_effect_state("r1", "inv1", SideEffectClass::Pure).unwrap(), EffectState::None);
        assert_eq!(s.recover_effect_state("r1", "inv1", SideEffectClass::ReadOnly).unwrap(), EffectState::None);
    }

    #[test]
    fn finished_invocation_is_not_in_crash_window() {
        let s = SqliteRunStore::open_in_memory().unwrap();
        s.seed_budget("r1", 5, 0, 0, 0).unwrap();
        s.tx_pre_execute("r1", "n1", "inv1").unwrap();
        s.append_event("r1", TraceEvent::InvocationFinished(sample_receipt("inv1")), None).unwrap();
        assert!(!s.is_in_crash_window("r1", "inv1").unwrap());
    }
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p interpreter-runtime store::wal_tests`
Expected: FAIL — methods unimplemented.

- [ ] **Step 3: Implement the two-transaction helpers + recovery scan**

```rust
use interpreter_protocol::graph::{SideEffectClass, NodeState};
use interpreter_protocol::invocation::{EffectState, ExecutionReceipt};

impl SqliteRunStore {
    pub fn seed_budget(&self, run_id: &str, step: u32, retrieval: u32, retry: u32, replan: u32) -> rusqlite::Result<()> {
        self.conn.execute("INSERT OR REPLACE INTO budget(run_id,step,retrieval,retry,replan) VALUES(?1,?2,?3,?4,?5)",
            params![run_id, step, retrieval, retry, replan])?; Ok(())
    }
    pub fn budget_step(&self, run_id: &str) -> rusqlite::Result<u32> {
        self.conn.query_row("SELECT step FROM budget WHERE run_id=?1", params![run_id], |r| r.get(0))
    }
    pub fn node_state(&self, run_id: &str, node_id: &str) -> rusqlite::Result<Option<NodeState>> {
        let s: Option<String> = self.conn.query_row("SELECT state FROM node_state WHERE run_id=?1 AND node_id=?2",
            params![run_id, node_id], |r| r.get(0)).ok();
        Ok(s.map(|s| serde_json::from_str(&format!("\"{s}\"")).unwrap()))
    }
    fn set_state_tx(tx: &rusqlite::Transaction, run_id: &str, node_id: &str, st: NodeState) -> rusqlite::Result<()> {
        let s = match st { NodeState::Pending=>"Pending", NodeState::Running=>"Running", NodeState::Suspended=>"Suspended",
            NodeState::Done=>"Done", NodeState::Failed=>"Failed", NodeState::Blocked=>"Blocked" };
        tx.execute("INSERT OR REPLACE INTO node_state(run_id,node_id,state) VALUES(?1,?2,?3)", params![run_id, node_id, s])?; Ok(())
    }

    /// Transaction ONE: state→Running, spend Step, write InvocationStarted — atomic, BEFORE the external call.
    pub fn tx_pre_execute(&self, run_id: &str, node_id: &str, invocation_id: &str) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        Self::set_state_tx(&tx, run_id, node_id, NodeState::Running)?;
        let step: i64 = tx.query_row("SELECT step FROM budget WHERE run_id=?1", params![run_id], |r| r.get(0))?;
        if step <= 0 { return Err(rusqlite::Error::QueryReturnedNoRows); } // caller maps to StepExhausted
        tx.execute("UPDATE budget SET step=step-1 WHERE run_id=?1", params![run_id])?;
        let seq = Self::next_seq(&tx, run_id)?;
        tx.execute("INSERT INTO trace(run_id,commit_seq,at,logical,payload) VALUES(?1,?2,?3,NULL,?4)",
            params![run_id, seq, chrono::Utc::now().to_rfc3339(),
                serde_json::to_string(&TraceEvent::InvocationStarted { invocation_id: invocation_id.into() }).unwrap()])?;
        tx.commit()
    }

    /// Transaction TWO: write InvocationFinished + new node state — atomic, AFTER the external call.
    pub fn tx_post_execute(&self, run_id: &str, node_id: &str, receipt: &ExecutionReceipt, new_state: NodeState) -> rusqlite::Result<u64> {
        let tx = self.conn.unchecked_transaction()?;
        let seq = Self::next_seq(&tx, run_id)?;
        tx.execute("INSERT INTO trace(run_id,commit_seq,at,logical,payload) VALUES(?1,?2,?3,NULL,?4)",
            params![run_id, seq, chrono::Utc::now().to_rfc3339(),
                serde_json::to_string(&TraceEvent::InvocationFinished(receipt.clone())).unwrap()])?;
        Self::set_state_tx(&tx, run_id, node_id, new_state)?;
        tx.commit()?; Ok(seq)
    }

    pub fn is_in_crash_window(&self, run_id: &str, invocation_id: &str) -> rusqlite::Result<bool> {
        let started = self.has_event(run_id, |e| matches!(e, TraceEvent::InvocationStarted { invocation_id: i } if i==invocation_id))?;
        let finished = self.has_event(run_id, |e| matches!(e, TraceEvent::InvocationFinished(r) if r.invocation_id==invocation_id))?;
        Ok(started && !finished)
    }

    /// Crash recovery (spec §4): Started∧¬Finished → classify by side_effect.
    pub fn recover_effect_state(&self, run_id: &str, invocation_id: &str, se: SideEffectClass) -> rusqlite::Result<EffectState> {
        if !self.is_in_crash_window(run_id, invocation_id)? { return Ok(EffectState::None); }
        Ok(match se {
            SideEffectClass::Pure | SideEffectClass::ReadOnly => EffectState::None,
            SideEffectClass::Reversible | SideEffectClass::Irreversible => EffectState::Unknown,
        })
    }

    fn has_event(&self, run_id: &str, pred: impl Fn(&TraceEvent) -> bool) -> rusqlite::Result<bool> {
        Ok(self.read_trace(run_id)?.iter().any(|e| pred(&e.event)))
    }
}
```

- [ ] **Step 4: Run + commit**

Run: `cargo test -p interpreter-runtime store::` → PASS
```bash
git add crates/interpreter-runtime/src/store.rs
git commit -m "feat(sp-a): WAL two-transaction commit + crash-window recovery by side_effect"
```

---

## Phase 5 — Locks, executor (two-phase), approval

### Task 5.1: Ordered multi-lock table (`locks.rs`)

**Files:**
- Modify: `crates/interpreter-runtime/src/locks.rs`

- [ ] **Step 1: Write the failing tests**

```rust
use interpreter_protocol::graph::{AccessMode, ResolvedResourceClaim};

#[derive(Default)]
pub struct LockTable { held: std::collections::HashMap<String, AccessMode> }

#[cfg(test)]
mod tests {
    use super::*;
    fn claim(key: &str, a: AccessMode) -> ResolvedResourceClaim { ResolvedResourceClaim { key: key.into(), access: a } }

    #[test]
    fn exclusive_write_conflicts_with_any_held() {
        let mut t = LockTable::default();
        assert!(t.try_acquire(&[claim("db:prod", AccessMode::ExclusiveWrite)]).is_ok());
        assert!(t.try_acquire(&[claim("db:prod", AccessMode::SharedRead)]).is_err());
    }
    #[test]
    fn shared_reads_coexist() {
        let mut t = LockTable::default();
        assert!(t.try_acquire(&[claim("f:x", AccessMode::SharedRead)]).is_ok());
        assert!(t.try_acquire(&[claim("f:x", AccessMode::SharedRead)]).is_ok());
    }
    #[test]
    fn multi_lock_is_all_or_release() {
        let mut t = LockTable::default();
        t.try_acquire(&[claim("b", AccessMode::ExclusiveWrite)]).unwrap();
        assert!(t.try_acquire(&[claim("a", AccessMode::ExclusiveWrite), claim("b", AccessMode::ExclusiveWrite)]).is_err());
        assert!(t.try_acquire(&[claim("a", AccessMode::ExclusiveWrite)]).is_ok()); // 'a' not left held
    }
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p interpreter-runtime locks::`
Expected: FAIL.

- [ ] **Step 3: Implement (check-all then grant; sort by key)**

```rust
impl LockTable {
    pub fn try_acquire(&mut self, claims: &[ResolvedResourceClaim]) -> Result<Vec<String>, String> {
        let mut sorted: Vec<&ResolvedResourceClaim> = claims.iter().collect();
        sorted.sort_by(|a, b| a.key.cmp(&b.key));
        for c in &sorted {
            match (self.held.get(&c.key), c.access) {
                (Some(AccessMode::ExclusiveWrite), _) | (Some(_), AccessMode::ExclusiveWrite) =>
                    return Err(format!("lock conflict: {}", c.key)),
                _ => {}
            }
        }
        let mut acquired = Vec::new();
        for c in &sorted { self.held.insert(c.key.clone(), c.access); acquired.push(c.key.clone()); }
        Ok(acquired)
    }
    pub fn release(&mut self, keys: &[String]) { for k in keys { self.held.remove(k); } }
}
```

- [ ] **Step 4: Run + commit**

Run: `cargo test -p interpreter-runtime locks::` → PASS
```bash
git add crates/interpreter-runtime/src/locks.rs
git commit -m "feat(sp-a): ordered all-or-release multi-lock table"
```

### Task 5.2: Approval authority sign/verify (`approval.rs`)

**Files:**
- Modify: `crates/interpreter-runtime/src/approval.rs`

- [ ] **Step 1: Write the failing tests**

```rust
use interpreter_protocol::approval::*;
use interpreter_protocol::invocation::ExecutorIdentity;

pub struct ApprovalAuthority { pub key_id: String, key: [u8; 32] }

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    fn subject() -> ApprovalSubject {
        ApprovalSubject { run_id:"r".into(), graph_revision:1, node_id:"n".into(), invocation_generation:0,
            executor_fingerprint: executor_fingerprint(&ExecutorIdentity::Tool{id:"t".into(),version:"1".into()}),
            normalized_args_hash:"a".into(), idempotency_key_hash:None, capability_grant_hash:"g".into(),
            policy_hash:"p".into(), expires_at: Utc::now() + chrono::Duration::hours(1) }
    }
    #[test]
    fn signed_receipt_verifies_and_tamper_is_rejected() {
        let auth = ApprovalAuthority::new("k1", [7u8;32]);
        let r = auth.sign(subject(), ApprovalDecision::Approved, "alice");
        assert!(auth.verify(&r));
        let mut t = r.clone(); t.subject.normalized_args_hash = "DIFFERENT".into();
        assert!(!auth.verify(&t));
    }
    #[test]
    fn wrong_key_fails_verification() {
        let a1 = ApprovalAuthority::new("k1", [1u8;32]);
        let a2 = ApprovalAuthority::new("k1", [2u8;32]);
        let r = a1.sign(subject(), ApprovalDecision::Approved, "alice");
        assert!(!a2.verify(&r));
    }
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p interpreter-runtime approval::tests`
Expected: FAIL.

- [ ] **Step 3: Implement (keyed BLAKE3 = HMAC-equivalent)**

```rust
use interpreter_protocol::hash::canonical_hash;
use interpreter_protocol::invocation::ExecutorIdentity;

pub fn executor_fingerprint(e: &ExecutorIdentity) -> String { canonical_hash(e) }

impl ApprovalAuthority {
    pub fn new(key_id: &str, key: [u8;32]) -> Self { Self { key_id: key_id.into(), key } }
    fn mac(&self, s: &ApprovalSubject, d: &ApprovalDecision, who: &str, at: &chrono::DateTime<chrono::Utc>) -> String {
        let payload = serde_json::json!({ "subject_hash": canonical_hash(s), "decision": d, "approver": who, "at": at.to_rfc3339() });
        blake3::keyed_hash(&self.key, canonical_hash(&payload).as_bytes()).to_hex().to_string()
    }
    pub fn sign(&self, subject: ApprovalSubject, decision: ApprovalDecision, approver: &str) -> ApprovalReceipt {
        let approved_at = chrono::Utc::now();
        let signature = self.mac(&subject, &decision, approver, &approved_at);
        ApprovalReceipt { approval_id: canonical_hash(&(&subject, approver, approved_at.to_rfc3339())),
            subject, decision, approver_id: approver.into(), approved_at,
            signature, signature_algorithm: "blake3-keyed".into(), key_id: self.key_id.clone() }
    }
    pub fn verify(&self, r: &ApprovalReceipt) -> bool {
        if r.key_id != self.key_id || r.signature_algorithm != "blake3-keyed" { return false; }
        let expect = self.mac(&r.subject, &r.decision, &r.approver_id, &r.approved_at);
        ct_eq(expect.as_bytes(), r.signature.as_bytes())
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() { return false; }
    let mut diff = 0u8; for (x, y) in a.iter().zip(b) { diff |= x ^ y; } diff == 0
}
```

- [ ] **Step 4: Run + commit**

Run: `cargo test -p interpreter-runtime approval::tests` → PASS
```bash
git add crates/interpreter-runtime/src/approval.rs
git commit -m "feat(sp-a): approval signing/verification (keyed blake3) + executor fingerprint"
```

### Task 5.3: effective_approval (multi-party max) + gate compare

**Files:**
- Modify: `crates/interpreter-runtime/src/approval.rs`

- [ ] **Step 1: Write the failing tests**

```rust
#[cfg(test)]
mod gate_tests {
    use super::*;
    use interpreter_protocol::graph::SideEffectClass;
    use interpreter_protocol::invocation::ExecutorIdentity;
    use chrono::Utc;

    #[test]
    fn effective_takes_strictest_party() {
        assert!(effective_approval(None, true, SideEffectClass::ReadOnly)); // system forces it
    }
    #[test]
    fn irreversible_forces_approval_even_if_parties_silent() {
        assert!(effective_approval(None, false, SideEffectClass::Irreversible));
    }
    #[test]
    fn pure_with_no_party_requires_nothing() {
        assert!(!effective_approval(None, false, SideEffectClass::Pure));
    }
    #[test]
    fn gate_matches_only_on_full_subject_equality_and_unexpired() {
        let subj = ApprovalSubject { run_id:"r".into(), graph_revision:1, node_id:"n".into(), invocation_generation:0,
            executor_fingerprint: executor_fingerprint(&ExecutorIdentity::Tool{id:"t".into(),version:"1".into()}),
            normalized_args_hash:"a".into(), idempotency_key_hash:None, capability_grant_hash:"g".into(),
            policy_hash:"p".into(), expires_at: Utc::now() + chrono::Duration::hours(1) };
        let auth = ApprovalAuthority::new("k1", [9u8;32]);
        let receipt = auth.sign(subj.clone(), ApprovalDecision::Approved, "bob");
        assert!(gate_admits(&auth, &receipt, &subj));
        let mut subj2 = subj.clone(); subj2.normalized_args_hash = "CHANGED".into();
        assert!(!gate_admits(&auth, &receipt, &subj2));
    }
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p interpreter-runtime approval::gate`
Expected: FAIL.

- [ ] **Step 3: Implement**

```rust
use interpreter_protocol::graph::{ApprovalMode, ApprovalPolicy, SideEffectClass};

/// Strictest-of-all-parties (spec §2.4). tenant/user/env/tool folded into `system_forced` by the host.
pub fn effective_approval(skill: Option<&ApprovalPolicy>, system_forced: bool, se: SideEffectClass) -> bool {
    let skill_requires = matches!(skill, Some(p) if !matches!(p.mode, ApprovalMode::Never));
    let se_floor = matches!(se, SideEffectClass::Irreversible);
    skill_requires || system_forced || se_floor
}

/// Gate: verify signature, decision Approved, full subject equality, not expired.
pub fn gate_admits(auth: &ApprovalAuthority, receipt: &ApprovalReceipt, current: &ApprovalSubject) -> bool {
    auth.verify(receipt)
        && matches!(receipt.decision, ApprovalDecision::Approved)
        && &receipt.subject == current
        && receipt.subject.expires_at > chrono::Utc::now()
}
```

- [ ] **Step 4: Run + commit**

Run: `cargo test -p interpreter-runtime approval::` → PASS
```bash
git add crates/interpreter-runtime/src/approval.rs
git commit -m "feat(sp-a): effective_approval multi-party max + gate full-subject compare"
```

### Task 5.4: DefaultNodeExecutor — prepare/revalidate/execute + ToolHost test double

**Files:**
- Modify: `crates/interpreter-runtime/src/executor.rs`

- [ ] **Step 1: Write the ToolHost trait + failing tests**

```rust
use async_trait::async_trait;
use interpreter_protocol::invocation::*;
use interpreter_protocol::graph::*;
use interpreter_protocol::approval::*;
use interpreter_protocol::traits::*;
use interpreter_protocol::data::{DataEnvelope, TrustLevel};
use interpreter_protocol::hash::canonical_hash;

/// Seam to the outside world. Real impls call MCP/native tools/models; tests script outcomes.
#[async_trait]
pub trait ToolHost: Send + Sync {
    async fn resolve(&self, capability_ref: &Option<String>) -> Option<(ExecutorIdentity, ResolvedTool)>;
    async fn invoke(&self, inv: &PreparedInvocation) -> ExecutionReceipt;
    async fn epochs(&self) -> (u64, u64); // (policy_epoch, authority_epoch)
    async fn tool_present(&self, executor: &ExecutorIdentity) -> bool;
}

pub struct DefaultNodeExecutor<H: ToolHost> { pub host: H, pub now: fn() -> chrono::DateTime<chrono::Utc> }

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Scripted { epochs: Mutex<(u64,u64)>, present: Mutex<bool> }
    #[async_trait]
    impl ToolHost for Scripted {
        async fn resolve(&self, c: &Option<String>) -> Option<(ExecutorIdentity, ResolvedTool)> {
            c.as_ref().map(|id| (ExecutorIdentity::Tool { id: id.clone(), version: "1".into() },
                ResolvedTool { id: id.clone(), version: "1".into(), supports_status_query: true }))
        }
        async fn invoke(&self, inv: &PreparedInvocation) -> ExecutionReceipt {
            ExecutionReceipt { invocation_id: inv.prepared_hash.clone(), executor: inv.executor.clone(), attempt: 1,
                idempotency_key: inv.idempotency_key.clone(), effect_state: EffectState::Committed,
                outcome: NodeOutcome::Success(DataEnvelope { value: serde_json::json!({"ok":true}), provenance: vec![],
                    trust: TrustLevel::Trusted, taint: vec![], content_hash: "h".into(), schema_id: None }), sub: None }
        }
        async fn epochs(&self) -> (u64,u64) { *self.epochs.lock().unwrap() }
        async fn tool_present(&self, _e: &ExecutorIdentity) -> bool { *self.present.lock().unwrap() }
    }

    fn node(approval: Option<ApprovalPolicy>, se: SideEffectClass, cap: Option<String>) -> ExecNode {
        ExecNode { id:"n1".into(), kind:NodeKind::Deterministic, capability:vec![], capability_ref: cap,
            inputs:vec![], output_schema: serde_json::json!({}), side_effect: se, resource_claims:vec![],
            timeout: std::time::Duration::from_secs(5), criticality:NodeCriticality::Required, requires_approval: approval,
            preconditions:vec![], postconditions:vec![], evaluator_ref:None }
    }
    fn req(n: ExecNode) -> PrepareRequest {
        PrepareRequest { run_id:"r".into(), graph_revision:1, node:n, attempt:1,
            ctx: interpreter_protocol::data::NodeCtx { inputs: Default::default(), last_error: None } }
    }

    #[tokio::test]
    async fn prepare_ready_when_no_approval_required() {
        let ex = DefaultNodeExecutor { host: Scripted { epochs: Mutex::new((1,1)), present: Mutex::new(true) }, now: chrono::Utc::now };
        match ex.prepare(&req(node(None, SideEffectClass::ReadOnly, Some("pg_query".into())))).await {
            PrepareResult::Ready(p) => assert!(p.approval_subject.is_none()), other => panic!("{other:?}") }
    }
    #[tokio::test]
    async fn prepare_awaiting_carries_prepared_invocation() {
        let ex = DefaultNodeExecutor { host: Scripted { epochs: Mutex::new((1,1)), present: Mutex::new(true) }, now: chrono::Utc::now };
        let n = node(Some(ApprovalPolicy { reason:"x".into(), mode:ApprovalMode::OncePerInvocation, min_risk:RiskLevel::Medium, ttl_secs:3600 }),
            SideEffectClass::Reversible, Some("pg_query".into()));
        match ex.prepare(&req(n)).await {
            PrepareResult::AwaitingApproval { prepared, .. } => assert!(prepared.approval_subject.is_some()),
            other => panic!("expected AwaitingApproval, got {other:?}") }
    }
    #[tokio::test]
    async fn prepare_capability_missing_when_unresolvable() {
        let ex = DefaultNodeExecutor { host: Scripted { epochs: Mutex::new((1,1)), present: Mutex::new(true) }, now: chrono::Utc::now };
        match ex.prepare(&req(node(None, SideEffectClass::ReadOnly, None))).await {
            PrepareResult::CapabilityMissing { .. } => {}, other => panic!("{other:?}") }
    }
    #[tokio::test]
    async fn revalidate_rejects_on_epoch_drift() {
        let ex = DefaultNodeExecutor { host: Scripted { epochs: Mutex::new((1,1)), present: Mutex::new(true) }, now: chrono::Utc::now };
        let prepared = match ex.prepare(&req(node(None, SideEffectClass::ReadOnly, Some("pg_query".into())))).await {
            PrepareResult::Ready(p) => p, o => panic!("{o:?}") };
        *ex.host.epochs.lock().unwrap() = (2, 1);
        assert!(ex.revalidate(&prepared).await.is_err());
    }
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p interpreter-runtime executor::`
Expected: FAIL — methods unimplemented.

- [ ] **Step 3: Implement prepare/revalidate/execute**

```rust
impl<H: ToolHost> DefaultNodeExecutor<H> {
    fn args_hash(req: &PrepareRequest) -> String {
        canonical_hash(&serde_json::json!({ "params": req.ctx.inputs.keys().collect::<Vec<_>>() }))
    }
    fn build_prepared(&self, req: &PrepareRequest, executor: ExecutorIdentity, policy_epoch: u64,
                      authority_epoch: u64, approval_subject: Option<ApprovalSubject>) -> PreparedInvocation {
        let identity = InvocationIdentity { run_id: req.run_id.clone(), graph_revision: req.graph_revision,
            node_id: req.node.id.clone(), execution_generation: 0 };
        let idempotency_key = match req.node.side_effect {
            SideEffectClass::Reversible | SideEffectClass::Irreversible => Some(canonical_hash(&identity)),
            _ => None };
        let now = (self.now)();
        let mut p = PreparedInvocation {
            identity, executor,
            normalized_args: serde_json::json!({ "params": req.ctx.inputs.keys().collect::<Vec<_>>() }),
            normalized_args_hash: Self::args_hash(req),
            authority: CapabilityGrant { axes: req.node.capability.clone(),
                tools: req.node.capability_ref.clone().into_iter().collect() },
            policy_hash: canonical_hash(&req.node.requires_approval), resource_claims: vec![],
            approval_subject, idempotency_key,
            prepared_at: now, expires_at: now + chrono::Duration::seconds(req.node.timeout.as_secs() as i64 + 300),
            policy_epoch, authority_epoch, prepared_hash: String::new() };
        p.prepared_hash = canonical_hash(&(&p.identity, &p.normalized_args_hash, &p.policy_hash, p.policy_epoch, p.authority_epoch));
        p
    }
}

#[async_trait]
impl<H: ToolHost> NodeExecutor for DefaultNodeExecutor<H> {
    async fn prepare(&self, req: &PrepareRequest) -> PrepareResult {
        let (executor, _tool) = match self.host.resolve(&req.node.capability_ref).await {
            Some(x) => x,
            None => return PrepareResult::CapabilityMissing {
                capability_ref: req.node.capability_ref.clone().unwrap_or_default(), detail: "unresolved".into() } };
        let (policy_epoch, authority_epoch) = self.host.epochs().await;
        let needs = crate::approval::effective_approval(req.node.requires_approval.as_ref(), false, req.node.side_effect);
        let approval_subject = if needs {
            let now = (self.now)();
            Some(ApprovalSubject {
                run_id: req.run_id.clone(), graph_revision: req.graph_revision, node_id: req.node.id.clone(),
                invocation_generation: 0, executor_fingerprint: crate::approval::executor_fingerprint(&executor),
                normalized_args_hash: Self::args_hash(req), idempotency_key_hash: None,
                capability_grant_hash: canonical_hash(&req.node.capability),
                policy_hash: canonical_hash(&req.node.requires_approval),
                expires_at: now + chrono::Duration::seconds(req.node.requires_approval.as_ref().map(|p| p.ttl_secs).unwrap_or(3600) as i64) })
        } else { None };
        let prepared = self.build_prepared(req, executor, policy_epoch, authority_epoch, approval_subject);
        if needs { PrepareResult::AwaitingApproval { token: prepared.prepared_hash.clone(), prepared } }
        else { PrepareResult::Ready(prepared) }
    }

    async fn revalidate(&self, inv: &PreparedInvocation) -> Result<(), PrepareResult> {
        let (p, a) = self.host.epochs().await;
        if p != inv.policy_epoch || a != inv.authority_epoch {
            return Err(PrepareResult::Failed(PrepareError::Transient("epoch drift".into()))); }
        if (self.now)() >= inv.expires_at {
            return Err(PrepareResult::Failed(PrepareError::Transient("prepared expired".into()))); }
        if !self.host.tool_present(&inv.executor).await {
            return Err(PrepareResult::Failed(PrepareError::Permanent("tool gone".into()))); }
        Ok(())
    }

    async fn execute(&self, inv: &PreparedInvocation) -> ExecutionReceipt { self.host.invoke(inv).await }
}
```

- [ ] **Step 4: Run + commit**

Run: `cargo test -p interpreter-runtime executor::` → PASS
```bash
git add crates/interpreter-runtime/src/executor.rs
git commit -m "feat(sp-a): two-phase NodeExecutor (prepare carries approval, revalidate guards TOCTOU)"
```

---

## Phase 6 — Evaluator + RecoveryManager

### Task 6.1: DefaultEvaluator (conditions → Verdict)

**Files:**
- Modify: `crates/interpreter-runtime/src/evaluator.rs`

- [ ] **Step 1: Write the failing tests**

```rust
use interpreter_protocol::graph::*;
use interpreter_protocol::invocation::*;
use interpreter_protocol::recovery::*;
use interpreter_protocol::traits::Evaluator;
use interpreter_protocol::data::{DataEnvelope, TrustLevel};

pub struct DefaultEvaluator;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn receipt(value: serde_json::Value) -> ExecutionReceipt {
        ExecutionReceipt { invocation_id:"i".into(), executor: ExecutorIdentity::Tool{id:"t".into(),version:"1".into()},
            attempt:1, idempotency_key:None, effect_state: EffectState::Committed,
            outcome: NodeOutcome::Success(DataEnvelope { value, provenance:vec![], trust: TrustLevel::Trusted, taint:vec![],
                content_hash:"h".into(), schema_id:None }), sub: None }
    }
    fn node_with_post(conds: Vec<ConditionSpec>) -> ExecNode {
        ExecNode { id:"n".into(), kind:NodeKind::Deterministic, capability:vec![], capability_ref:None, inputs:vec![],
            output_schema: json!({}), side_effect:SideEffectClass::ReadOnly, resource_claims:vec![],
            timeout: std::time::Duration::from_secs(1), criticality:NodeCriticality::Required, requires_approval:None,
            preconditions:vec![], postconditions:conds, evaluator_ref:None }
    }

    #[test]
    fn passes_when_postcondition_met() {
        let n = node_with_post(vec![ConditionSpec { kind: ConditionKind::NumericMin, json_pointer:"/effective_samples".into(), value: json!(10) }]);
        assert!(matches!(DefaultEvaluator.evaluate(&n, &receipt(json!({"effective_samples": 12}))), Verdict::Pass(_)));
    }
    #[test]
    fn needs_recovery_when_below_min() {
        let n = node_with_post(vec![ConditionSpec { kind: ConditionKind::NumericMin, json_pointer:"/effective_samples".into(), value: json!(10) }]);
        assert!(matches!(DefaultEvaluator.evaluate(&n, &receipt(json!({"effective_samples": 3}))), Verdict::NeedsRecovery(FailureClass::PostconditionFailed(_))));
    }
    #[test]
    fn schema_violation_maps_to_needs_recovery() {
        let n = node_with_post(vec![]);
        let r = ExecutionReceipt { outcome: NodeOutcome::SchemaViolation { detail: "bad".into() }, ..receipt(json!({})) };
        assert!(matches!(DefaultEvaluator.evaluate(&n, &r), Verdict::NeedsRecovery(FailureClass::SchemaViolation(_))));
    }
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p interpreter-runtime evaluator::`
Expected: FAIL.

- [ ] **Step 3: Implement**

```rust
use interpreter_protocol::hash::canonical_hash;

impl Evaluator for DefaultEvaluator {
    fn evaluate(&self, node: &ExecNode, receipt: &ExecutionReceipt) -> Verdict {
        let env = match &receipt.outcome {
            NodeOutcome::Success(e) => e,
            NodeOutcome::SchemaViolation { detail } => return Verdict::NeedsRecovery(FailureClass::SchemaViolation(detail.clone())),
            NodeOutcome::ExecutionError(e) => return Verdict::NeedsRecovery(FailureClass::ToolError(e.clone())),
        };
        for c in &node.postconditions {
            if !check_condition(&env.value, c) {
                return Verdict::NeedsRecovery(FailureClass::PostconditionFailed(c.json_pointer.clone()));
            }
        }
        Verdict::Pass(StepEvidence { node_id: node.id.clone(), output_hash: canonical_hash(&env.value) })
    }
}

fn check_condition(value: &serde_json::Value, c: &ConditionSpec) -> bool {
    let at = value.pointer(&c.json_pointer);
    match c.kind {
        ConditionKind::Exists => at.is_some(),
        ConditionKind::Equals => at == Some(&c.value),
        ConditionKind::NumericMin => matches!((at.and_then(|v| v.as_f64()), c.value.as_f64()), (Some(a), Some(m)) if a >= m),
        ConditionKind::NumericMax => matches!((at.and_then(|v| v.as_f64()), c.value.as_f64()), (Some(a), Some(m)) if a <= m),
    }
}
```

- [ ] **Step 4: Run + commit**

Run: `cargo test -p interpreter-runtime evaluator::` → PASS
```bash
git add crates/interpreter-runtime/src/evaluator.rs
git commit -m "feat(sp-a): DefaultEvaluator (postconditions → Verdict, schema/tool failures)"
```

### Task 6.2: DefaultRecoveryManager (EffectState-driven, status-query gating)

**Files:**
- Modify: `crates/interpreter-runtime/src/recovery.rs`

- [ ] **Step 1: Write the failing tests**

```rust
use interpreter_protocol::recovery::*;
use interpreter_protocol::invocation::*;
use interpreter_protocol::graph::*;
use interpreter_protocol::budget::*;
use interpreter_protocol::traits::{RecoveryManager, ResolvedTool, ExecutionError};

pub struct DefaultRecoveryManager;

#[cfg(test)]
mod tests {
    use super::*;
    fn node() -> ExecNode {
        ExecNode { id:"n".into(), kind:NodeKind::Deterministic, capability:vec![], capability_ref:None, inputs:vec![],
            output_schema: serde_json::json!({}), side_effect:SideEffectClass::Reversible, resource_claims:vec![],
            timeout: std::time::Duration::from_secs(1), criticality:NodeCriticality::Required, requires_approval:None,
            preconditions:vec![], postconditions:vec![], evaluator_ref:None }
    }
    fn receipt(es: EffectState) -> ExecutionReceipt {
        ExecutionReceipt { invocation_id:"i".into(), executor: ExecutorIdentity::Tool{id:"t".into(),version:"1".into()},
            attempt:1, idempotency_key:None, effect_state: es,
            outcome: NodeOutcome::ExecutionError(ExecutionError::Transient("net".into())), sub:None }
    }
    fn ctx<'a>(n:&'a ExecNode, fc:&'a FailureClass, r:&'a ExecutionReceipt, alts:&'a [ResolvedTool], hist:&'a [RecoveryAction]) -> RecoveryContext<'a> {
        RecoveryContext { node:n, attempt:1, failure:fc, receipt:Some(r), alternatives:alts, history:hist, graph_revision:1, is_required_output:true }
    }

    #[test]
    fn none_effect_transient_retries() {
        let mut l = BudgetLedger { step:5, retrieval:0, retry:2, replan:0 };
        let n = node(); let r = receipt(EffectState::None);
        let fc = FailureClass::ToolError(ExecutionError::Transient("net".into()));
        assert!(matches!(DefaultRecoveryManager.recover(&ctx(&n,&fc,&r,&[],&[]), &mut l),
            RecoveryAction::RetrySameNode { reuse_idempotency_key: true, .. }));
        assert_eq!(l.retry, 1);
    }
    #[test]
    fn committed_effect_never_retries() {
        let mut l = BudgetLedger { step:5, retrieval:0, retry:2, replan:0 };
        let n = node(); let r = receipt(EffectState::Committed);
        let fc = FailureClass::ToolError(ExecutionError::Transient("net".into()));
        assert!(matches!(DefaultRecoveryManager.recover(&ctx(&n,&fc,&r,&[],&[]), &mut l),
            RecoveryAction::Compensate { .. } | RecoveryAction::RequestHumanDecision { .. }));
        assert_eq!(l.retry, 2);
    }
    #[test]
    fn unknown_with_queryable_tool_queries_first() {
        let mut l = BudgetLedger { step:5, retrieval:0, retry:2, replan:0 };
        let n = node(); let r = receipt(EffectState::Unknown);
        let fc = FailureClass::ToolError(ExecutionError::Transient("timeout".into()));
        let alts = vec![ResolvedTool { id:"t".into(), version:"1".into(), supports_status_query: true }];
        assert!(matches!(DefaultRecoveryManager.recover(&ctx(&n,&fc,&r,&alts,&[]), &mut l),
            RecoveryAction::QueryInvocationStatus { .. }));
    }
    #[test]
    fn unknown_without_query_goes_to_human() {
        let mut l = BudgetLedger { step:5, retrieval:0, retry:2, replan:0 };
        let n = node(); let r = receipt(EffectState::Unknown);
        let fc = FailureClass::ToolError(ExecutionError::Transient("timeout".into()));
        let alts = vec![ResolvedTool { id:"t".into(), version:"1".into(), supports_status_query: false }];
        assert!(matches!(DefaultRecoveryManager.recover(&ctx(&n,&fc,&r,&alts,&[]), &mut l),
            RecoveryAction::RequestHumanDecision { .. }));
    }
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p interpreter-runtime recovery::`
Expected: FAIL.

- [ ] **Step 3: Implement**

```rust
impl RecoveryManager for DefaultRecoveryManager {
    fn recover(&self, ctx: &RecoveryContext, ledger: &mut BudgetLedger) -> RecoveryAction {
        let effect = ctx.receipt.map(|r| r.effect_state).unwrap_or(EffectState::None);
        match effect {
            EffectState::Committed => return RecoveryAction::Compensate { invocation_id: inv_id(ctx), compensation_ref: "compensate".into() },
            EffectState::Prepared => return RecoveryAction::CommitPrepared { invocation_id: inv_id(ctx) },
            EffectState::Unknown => {
                let can_query = ctx.alternatives.iter().any(|t| t.supports_status_query);
                return if can_query { RecoveryAction::QueryInvocationStatus { invocation_id: inv_id(ctx) } }
                       else { RecoveryAction::RequestHumanDecision { reason: "unknown effect, tool not queryable".into() } };
            }
            EffectState::None => {}
        }
        match ctx.failure {
            FailureClass::ToolError(ExecutionError::Transient(_)) =>
                if ledger.consume(BudgetKind::Retry, 1).is_ok() {
                    RecoveryAction::RetrySameNode { delay: std::time::Duration::from_millis(200), reuse_idempotency_key: true }
                } else { RecoveryAction::Terminate(Termination::Unrecoverable("retry budget".into())) },
            FailureClass::ToolError(ExecutionError::Permanent(_)) | FailureClass::CapabilityMissing =>
                if !ctx.alternatives.is_empty() { RecoveryAction::ResolveAlternative }
                else if ledger.consume(BudgetKind::Retrieval, 1).is_ok() { RecoveryAction::Reretrieve }
                else { RecoveryAction::Terminate(Termination::Unrecoverable("no alternative".into())) },
            FailureClass::SchemaViolation(_) =>
                if ledger.consume(BudgetKind::Retry, 1).is_ok() {
                    RecoveryAction::RetrySameNode { delay: std::time::Duration::from_millis(0), reuse_idempotency_key: false }
                } else { RecoveryAction::Terminate(Termination::Unrecoverable("schema retry budget".into())) },
            FailureClass::InsufficientEvidence(_) | FailureClass::PreconditionFailed(_) | FailureClass::PostconditionFailed(_) =>
                if ledger.consume(BudgetKind::Retrieval, 1).is_ok() { RecoveryAction::Reretrieve }
                else { RecoveryAction::Terminate(Termination::Unrecoverable("evidence".into())) },
            FailureClass::GraphInvalid(_) => RecoveryAction::Terminate(Termination::Unrecoverable("graph invalid (no v1 replan)".into())),
        }
    }
}

fn inv_id(ctx: &RecoveryContext) -> String { ctx.receipt.map(|r| r.invocation_id.clone()).unwrap_or_default() }
```

- [ ] **Step 4: Run + commit**

Run: `cargo test -p interpreter-runtime recovery::` → PASS
```bash
git add crates/interpreter-runtime/src/recovery.rs
git commit -m "feat(sp-a): DefaultRecoveryManager (EffectState-first, status-query gating, budget)"
```

---

## Phase 7 — Interpreter loop (run to quiescence)

This wires compiler + validator + store + locks + executor + evaluator + recovery into the run-to-quiescence loop. Single-run, single-threaded scheduling for v1 (concurrency limits honored by serial dispatch; resource locks enforced via `LockTable`). `RunStatusLite::Running` is never returned; the loop returns a `QuiescentRunStatus`.

### Task 7.1: Test scaffolding (`test_support.rs`)

**Files:**
- Modify: `crates/interpreter-runtime/src/lib.rs` (declare `test_support`)
- Create: `crates/interpreter-runtime/src/test_support.rs`

- [ ] **Step 1: Declare the module** — in `src/lib.rs` add:
```rust
#[cfg(test)]
pub mod test_support;
```

- [ ] **Step 2: Write `src/test_support.rs`**

```rust
//! Shared test scaffolding for interpreter tests (compiler input + scripted host).
use async_trait::async_trait;
use agent_runtime::skill::{SkillManifest, SkillStep, compute_checksum};
use agent_runtime::intent::CapabilityAxis;
use interpreter_protocol::invocation::*;
use interpreter_protocol::traits::{ResolvedTool, TaskSpec};
use interpreter_protocol::data::{DataEnvelope, TrustLevel};
use interpreter_protocol::run::RunRequest;
use crate::executor::ToolHost;

pub struct TestHost;
#[async_trait]
impl ToolHost for TestHost {
    async fn resolve(&self, c: &Option<String>) -> Option<(ExecutorIdentity, ResolvedTool)> {
        let id = c.clone().unwrap_or_else(|| "model".into());
        Some((ExecutorIdentity::Tool { id: id.clone(), version: "1".into() },
              ResolvedTool { id, version: "1".into(), supports_status_query: true }))
    }
    async fn invoke(&self, inv: &PreparedInvocation) -> ExecutionReceipt {
        ExecutionReceipt { invocation_id: inv.prepared_hash.clone(), executor: inv.executor.clone(), attempt: 1,
            idempotency_key: inv.idempotency_key.clone(), effect_state: EffectState::Committed,
            outcome: NodeOutcome::Success(DataEnvelope { value: serde_json::json!({"ok":true}), provenance: vec![],
                trust: TrustLevel::Trusted, taint: vec![], content_hash: "h".into(), schema_id: None }), sub: None }
    }
    async fn epochs(&self) -> (u64, u64) { (1, 1) }
    async fn tool_present(&self, _e: &ExecutorIdentity) -> bool { true }
}

pub fn test_step(id: &str, kind: &str, se: &str, approval: bool) -> SkillStep {
    SkillStep { id: id.into(), kind: kind.into(), capability_ref: Some("pg_query".into()),
        capability_axes: vec![CapabilityAxis::Read], side_effect: se.into(), timeout_secs: 5, requires_approval: approval }
}
pub fn test_manifest(steps: Vec<SkillStep>) -> SkillManifest {
    let mut m = SkillManifest { id: "skill".into(), version: "1".into(), checksum: String::new(),
        requested_tools: vec!["pg_query".into()], capability_axes: vec![CapabilityAxis::Read],
        retrieval_doc: String::new(), steps };
    m.checksum = compute_checksum(&m); m
}
pub fn test_run_request() -> RunRequest {
    RunRequest { run_id: "run1".into(), skill_id: "skill".into(),
        task_spec: TaskSpec { goal: "g".into(), inputs: serde_json::json!({}) } }
}
```

- [ ] **Step 3: Build (no tests yet reference it; just confirm it compiles under cfg(test))**

Run: `cargo test -p interpreter-runtime test_support 2>&1 | tail -5`
Expected: compiles (0 tests in that module is fine).

- [ ] **Step 4: Commit**

```bash
git add crates/interpreter-runtime/src/lib.rs crates/interpreter-runtime/src/test_support.rs
git commit -m "test(sp-a): interpreter test scaffolding (TestHost + manifest helpers)"
```

### Task 7.2: SpineInterpreter — scheduling, two-phase dispatch, quiescence

**Files:**
- Modify: `crates/interpreter-runtime/src/interpreter.rs`

- [ ] **Step 1: Write the failing tests**

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use interpreter_protocol::run::QuiescentRunStatus;
    use interpreter_protocol::budget::BudgetLedger;
    use crate::store::SqliteRunStore;

    fn spine_with(steps: Vec<agent_runtime::skill::SkillStep>, step_budget: u32) -> Spine {
        let manifest = test_manifest(steps);
        let mut skills = std::collections::HashMap::new();
        skills.insert(manifest.id.clone(), manifest);
        Spine::new(Box::new(TestHost), SqliteRunStore::open_in_memory().unwrap(), skills,
            BudgetLedger { step: step_budget, retrieval: 5, retry: 5, replan: 0 })
    }

    #[tokio::test]
    async fn happy_path_two_readonly_nodes_completes() {
        let s = spine_with(vec![test_step("a","Deterministic","ReadOnly",false), test_step("b","Deterministic","ReadOnly",false)], 50);
        assert!(matches!(s.start(test_run_request()).await, QuiescentRunStatus::Completed));
    }

    #[tokio::test]
    async fn node_needing_approval_suspends_with_waiting_for_human() {
        let s = spine_with(vec![test_step("a","Deterministic","Irreversible",true)], 50);
        match s.start(test_run_request()).await {
            QuiescentRunStatus::WaitingForHuman { requests } => assert!(!requests.is_empty()),
            other => panic!("expected WaitingForHuman, got {other:?}") }
    }

    #[tokio::test]
    async fn step_budget_exhaustion_terminates() {
        let s = spine_with(vec![test_step("a","Deterministic","ReadOnly",false)], 0);
        assert!(matches!(s.start(test_run_request()).await, QuiescentRunStatus::Failed(_)));
    }
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p interpreter-runtime interpreter::`
Expected: FAIL — `Spine` unimplemented.

- [ ] **Step 3: Implement the Spine struct + boxed host** (loop in Step 4)

```rust
use std::collections::HashMap;
use async_trait::async_trait;
use interpreter_protocol::graph::{ExecGraph, ExecNode, NodeState, NodeCriticality, InputSource};
use interpreter_protocol::invocation::{PrepareRequest, PrepareResult, PreparedInvocation, ExecutionReceipt, ExecutorIdentity};
use interpreter_protocol::recovery::{Verdict, RecoveryAction, RecoveryContext};
use interpreter_protocol::budget::{BudgetLedger, BudgetKind, Termination};
use interpreter_protocol::trace::{TraceEvent, DecisionKind};
use interpreter_protocol::run::*;
use interpreter_protocol::traits::{Interpreter, SkillCompiler, GraphValidator, ResolvedTool};
use interpreter_protocol::data::NodeCtx;
use crate::compiler::DefaultSkillCompiler;
use crate::validate::StructureValidator;
use crate::evaluator::DefaultEvaluator;
use crate::recovery::DefaultRecoveryManager;
use crate::locks::LockTable;
use crate::executor::{DefaultNodeExecutor, ToolHost};

/// Boxes any ToolHost so the interpreter isn't generic over H.
pub struct HostBox(pub Box<dyn ToolHost>);
#[async_trait]
impl ToolHost for HostBox {
    async fn resolve(&self, c: &Option<String>) -> Option<(ExecutorIdentity, ResolvedTool)> { self.0.resolve(c).await }
    async fn invoke(&self, inv: &PreparedInvocation) -> ExecutionReceipt { self.0.invoke(inv).await }
    async fn epochs(&self) -> (u64,u64) { self.0.epochs().await }
    async fn tool_present(&self, e: &ExecutorIdentity) -> bool { self.0.tool_present(e).await }
}

pub struct Spine {
    compiler: DefaultSkillCompiler,
    executor: DefaultNodeExecutor<HostBox>,
    store: crate::store::SqliteRunStore,
    skills: HashMap<String, agent_runtime::skill::SkillManifest>,
    budget: BudgetLedger,
}

impl Spine {
    pub fn new(host: Box<dyn ToolHost>, store: crate::store::SqliteRunStore,
               skills: HashMap<String, agent_runtime::skill::SkillManifest>, budget: BudgetLedger) -> Self {
        Self { compiler: DefaultSkillCompiler { compiler_version: "sp-a-v1".into() },
            executor: DefaultNodeExecutor { host: HostBox(host), now: chrono::Utc::now },
            store, skills, budget }
    }
}

fn deps_done(node: &ExecNode, states: &HashMap<String, NodeState>) -> bool {
    node.inputs.iter().all(|b| match &b.source {
        InputSource::Node { node_id, .. } => matches!(states.get(node_id), Some(NodeState::Done)),
        _ => true,
    })
}
```

- [ ] **Step 4: Implement `run_to_quiescence` (add to `impl Spine`)**

```rust
impl Spine {
    async fn run_to_quiescence(&self, graph: &ExecGraph, run_id: &str) -> QuiescentRunStatus {
        let mut states: HashMap<String, NodeState> = graph.nodes.iter().map(|n| (n.id.clone(), NodeState::Pending)).collect();
        let mut budget = self.budget.clone();
        let mut locks = LockTable::default();
        let mut pending_human: Vec<HumanRequest> = vec![];

        loop {
            let next = graph.nodes.iter().find(|n| matches!(states.get(&n.id), Some(NodeState::Pending)) && deps_done(n, &states));
            let node = match next {
                Some(n) => n.clone(),
                None => {
                    let done = graph.nodes.iter().filter(|n| n.criticality == NodeCriticality::Required)
                        .all(|n| matches!(states.get(&n.id), Some(NodeState::Done)));
                    if done { return QuiescentRunStatus::Completed; }
                    if !pending_human.is_empty() { return QuiescentRunStatus::WaitingForHuman { requests: pending_human }; }
                    return QuiescentRunStatus::PartiallyCompleted;
                }
            };
            let req = PrepareRequest { run_id: run_id.into(), graph_revision: graph.revision, node: node.clone(),
                attempt: 1, ctx: NodeCtx { inputs: Default::default(), last_error: None } };
            let prepared = match self.executor.prepare(&req).await {
                PrepareResult::Ready(p) => p,
                PrepareResult::AwaitingApproval { token, prepared } => {
                    states.insert(node.id.clone(), NodeState::Suspended);
                    if let Some(s) = &prepared.approval_subject { let _ = self.store.append_event(run_id, TraceEvent::ApprovalRequested(s.clone()), None); }
                    pending_human.push(HumanRequest::Approval { token }); continue;
                }
                PrepareResult::CapabilityMissing { .. } | PrepareResult::Denied { .. } | PrepareResult::Failed(_) => {
                    if node.criticality == NodeCriticality::Required {
                        let _ = self.store.append_event(run_id, TraceEvent::Decision(DecisionKind::Terminated), None);
                        return QuiescentRunStatus::Failed(Termination::Unrecoverable("prepare failed".into()));
                    }
                    states.insert(node.id.clone(), NodeState::Blocked); continue;
                }
            };
            let lock_keys: Vec<String> = prepared.resource_claims.iter().map(|c| c.key.clone()).collect();
            if locks.try_acquire(&prepared.resource_claims).is_err() { states.insert(node.id.clone(), NodeState::Blocked); continue; }
            if self.executor.revalidate(&prepared).await.is_err() { locks.release(&lock_keys); states.insert(node.id.clone(), NodeState::Pending); continue; }

            let inv_id = prepared.prepared_hash.clone();
            if self.store.tx_pre_execute(run_id, &node.id, &inv_id).is_err() { locks.release(&lock_keys); return QuiescentRunStatus::Failed(Termination::StepExhausted); }
            if budget.consume(BudgetKind::Step, 1).is_err() { locks.release(&lock_keys); return QuiescentRunStatus::Failed(Termination::StepExhausted); }

            let receipt = self.executor.execute(&prepared).await;
            let verdict = DefaultEvaluator.evaluate(&node, &receipt);
            let new_state = if matches!(verdict, Verdict::Pass(_)) { NodeState::Done } else { NodeState::Failed };
            let _ = self.store.tx_post_execute(run_id, &node.id, &receipt, new_state);
            locks.release(&lock_keys);

            match verdict {
                Verdict::Pass(_) => { states.insert(node.id.clone(), NodeState::Done);
                    let _ = self.store.append_event(run_id, TraceEvent::Decision(DecisionKind::Passed(node.id.clone())), None); }
                Verdict::NeedsRecovery(fc) => {
                    let alts: Vec<ResolvedTool> = vec![];
                    let ctx = RecoveryContext { node: &node, attempt: 1, failure: &fc, receipt: Some(&receipt),
                        alternatives: &alts, history: &[], graph_revision: graph.revision,
                        is_required_output: node.criticality == NodeCriticality::Required };
                    match DefaultRecoveryManager.recover(&ctx, &mut budget) {
                        RecoveryAction::RetrySameNode { .. } | RecoveryAction::ResolveAlternative | RecoveryAction::Reretrieve =>
                            { states.insert(node.id.clone(), NodeState::Pending); }
                        RecoveryAction::Terminate(t) => return QuiescentRunStatus::Failed(t),
                        RecoveryAction::RequestHumanDecision { reason } => {
                            states.insert(node.id.clone(), NodeState::Suspended);
                            pending_human.push(HumanRequest::Decision { invocation_id: inv_id, reason }); }
                        _ => { states.insert(node.id.clone(), NodeState::Suspended);
                            pending_human.push(HumanRequest::Decision { invocation_id: inv_id, reason: "recovery op".into() }); }
                    }
                }
                Verdict::Block => { states.insert(node.id.clone(), NodeState::Blocked); }
                Verdict::Terminate(t) => return QuiescentRunStatus::Failed(t),
            }
        }
    }
}
```

- [ ] **Step 5: Implement the `Interpreter` trait (compile → validate → run)**

```rust
#[async_trait]
impl Interpreter for Spine {
    async fn start(&self, req: RunRequest) -> QuiescentRunStatus {
        let skill = match self.skills.get(&req.skill_id) {
            Some(s) => s, None => return QuiescentRunStatus::Failed(Termination::Unrecoverable("unknown skill".into())) };
        let graph = match self.compiler.compile(skill, &req.task_spec) {
            Ok(g) => g, Err(_) => return QuiescentRunStatus::Failed(Termination::Unrecoverable("compile".into())) };
        if StructureValidator.validate_structure(&graph).is_err() {
            return QuiescentRunStatus::Failed(Termination::Unrecoverable("invalid graph".into())); }
        let _ = self.store.seed_budget(&req.run_id, self.budget.step, self.budget.retrieval, self.budget.retry, self.budget.replan);
        self.run_to_quiescence(&graph, &req.run_id).await
    }
    async fn resume(&self, _run_id: &str, _ev: ExternalEvent) -> QuiescentRunStatus { QuiescentRunStatus::PartiallyCompleted } // v1 stub
    async fn cancel(&self, _run_id: &str) -> CancelResult { CancelResult::Cancelled }
    async fn status(&self, run_id: &str) -> RunSnapshot {
        RunSnapshot { run_id: run_id.into(), revision: 1, node_states: vec![], policy_epoch: 1, authority_epoch: 1 }
    }
}

/// Public constructor for integration tests / hosts.
pub fn new_with_host(host: Box<dyn ToolHost>, store: crate::store::SqliteRunStore,
    skills: HashMap<String, agent_runtime::skill::SkillManifest>, budget: BudgetLedger) -> Spine {
    Spine::new(host, store, skills, budget)
}
```

- [ ] **Step 6: Run the interpreter tests**

Run: `cargo test -p interpreter-runtime interpreter::`
Expected: PASS (Completed; approval → WaitingForHuman; step=0 → Failed).

- [ ] **Step 7: Commit**

```bash
git add crates/interpreter-runtime/src/interpreter.rs
git commit -m "feat(sp-a): run-to-quiescence interpreter (two-phase, WAL, suspend on approval)"
```

---

## Phase 8 — Fault-injection matrix (§7 release gate)

These integration tests are the acceptance gate. Each maps to a §7 row.

### Task 8.1: Store/approval-level fault tests

**Files:**
- Create: `crates/interpreter-runtime/tests/fault_injection.rs`

- [ ] **Step 1: Write the tests (crash window, side-effect split, forged approval)**

```rust
use interpreter_runtime::store::SqliteRunStore;
use interpreter_runtime::approval::{ApprovalAuthority, gate_admits, executor_fingerprint};
use interpreter_protocol::graph::SideEffectClass;
use interpreter_protocol::invocation::{EffectState, ExecutorIdentity};
use interpreter_protocol::approval::{ApprovalSubject, ApprovalDecision};

#[test]
fn fault_write_then_crash_is_unknown() {
    let s = SqliteRunStore::open_in_memory().unwrap();
    s.seed_budget("r", 5, 0, 0, 0).unwrap();
    s.tx_pre_execute("r", "n", "inv1").unwrap(); // started, no finished
    assert_eq!(s.recover_effect_state("r", "inv1", SideEffectClass::Irreversible).unwrap(), EffectState::Unknown);
}

#[test]
fn fault_pure_node_crash_is_retryable() {
    let s = SqliteRunStore::open_in_memory().unwrap();
    s.seed_budget("r", 5, 0, 0, 0).unwrap();
    s.tx_pre_execute("r", "n", "inv2").unwrap();
    assert_eq!(s.recover_effect_state("r", "inv2", SideEffectClass::Pure).unwrap(), EffectState::None);
}

#[test]
fn fault_forged_approval_is_rejected() {
    let auth = ApprovalAuthority::new("k", [3u8;32]);
    let subj = ApprovalSubject { run_id:"r".into(), graph_revision:1, node_id:"n".into(), invocation_generation:0,
        executor_fingerprint: executor_fingerprint(&ExecutorIdentity::Tool{id:"t".into(),version:"1".into()}),
        normalized_args_hash:"a".into(), idempotency_key_hash:None, capability_grant_hash:"g".into(),
        policy_hash:"p".into(), expires_at: chrono::Utc::now() + chrono::Duration::hours(1) };
    let receipt = auth.sign(subj.clone(), ApprovalDecision::Approved, "alice");
    let attacker = ApprovalAuthority::new("k", [99u8;32]); // wrong key
    assert!(!attacker.verify(&receipt));
    assert!(gate_admits(&auth, &receipt, &subj)); // genuine still admits
}
```

- [ ] **Step 2: Run**

Run: `cargo test -p interpreter-runtime --test fault_injection`
Expected: PASS.

- [ ] **Step 3: Commit**

```bash
git add crates/interpreter-runtime/tests/fault_injection.rs
git commit -m "test(sp-a): fault injection — crash window, side-effect split, forged approval"
```

### Task 8.2: End-to-end fault scenarios through the interpreter

**Files:**
- Modify: `crates/interpreter-runtime/tests/fault_injection.rs`

- [ ] **Step 1: Add a scriptable `FaultHost`**

```rust
use async_trait::async_trait;
use std::sync::Mutex;
use std::collections::VecDeque;
use interpreter_runtime::executor::ToolHost;
use interpreter_protocol::invocation::*;
use interpreter_protocol::traits::{ResolvedTool, ExecutionError};
use interpreter_protocol::data::{DataEnvelope, TrustLevel};

struct FaultHost {
    epochs: Mutex<(u64,u64)>, present: Mutex<bool>,
    script: Mutex<VecDeque<(EffectState, bool)>>, // (effect, success) per invoke
    supports_status_query: bool,
}
#[async_trait]
impl ToolHost for FaultHost {
    async fn resolve(&self, c: &Option<String>) -> Option<(ExecutorIdentity, ResolvedTool)> {
        let id = c.clone().unwrap_or_else(|| "t".into());
        Some((ExecutorIdentity::Tool { id: id.clone(), version: "1".into() },
              ResolvedTool { id, version: "1".into(), supports_status_query: self.supports_status_query }))
    }
    async fn invoke(&self, inv: &PreparedInvocation) -> ExecutionReceipt {
        let (es, ok) = self.script.lock().unwrap().pop_front().unwrap_or((EffectState::Committed, true));
        let outcome = if ok {
            NodeOutcome::Success(DataEnvelope { value: serde_json::json!({"ok":true}), provenance: vec![],
                trust: TrustLevel::Trusted, taint: vec![], content_hash: "h".into(), schema_id: None })
        } else { NodeOutcome::ExecutionError(ExecutionError::Transient("net".into())) };
        ExecutionReceipt { invocation_id: inv.prepared_hash.clone(), executor: inv.executor.clone(), attempt: 1,
            idempotency_key: inv.idempotency_key.clone(), effect_state: es, outcome, sub: None }
    }
    async fn epochs(&self) -> (u64,u64) { *self.epochs.lock().unwrap() }
    async fn tool_present(&self, _e: &ExecutorIdentity) -> bool { *self.present.lock().unwrap() }
}
```

- [ ] **Step 2: Write E2E scenario tests** building a `Spine` via `interpreter_runtime::interpreter::new_with_host`, asserting `QuiescentRunStatus` AND a trace invariant. Cover: transient-then-success retry (two `InvocationStarted` for the node), Unknown effect on non-queryable tool → `WaitingForHuman`, tool-absent at revalidate → re-prepare bounded by Step budget → `Failed(StepExhausted)`. Use a `SkillManifest` from `agent_runtime::skill` with one Reversible step (so retry is meaningful) and seed a small retry budget.

```rust
#[tokio::test]
async fn transient_then_success_retries_and_completes() {
    use interpreter_runtime::interpreter::new_with_host;
    use interpreter_runtime::store::SqliteRunStore;
    use interpreter_protocol::budget::BudgetLedger;
    use interpreter_protocol::run::{RunRequest, QuiescentRunStatus};
    use interpreter_protocol::traits::TaskSpec;
    use agent_runtime::skill::{SkillManifest, SkillStep, compute_checksum};
    use agent_runtime::intent::CapabilityAxis;

    let mut m = SkillManifest { id:"s".into(), version:"1".into(), checksum:String::new(),
        requested_tools: vec!["pg_query".into()], capability_axes: vec![CapabilityAxis::Read], retrieval_doc:String::new(),
        steps: vec![SkillStep { id:"a".into(), kind:"Deterministic".into(), capability_ref:Some("pg_query".into()),
            capability_axes: vec![CapabilityAxis::Read], side_effect:"ReadOnly".into(), timeout_secs:5, requires_approval:false }] };
    m.checksum = compute_checksum(&m);
    let mut skills = std::collections::HashMap::new(); skills.insert(m.id.clone(), m);

    let host = FaultHost { epochs: Mutex::new((1,1)), present: Mutex::new(true),
        script: Mutex::new(VecDeque::from(vec![(EffectState::None, false), (EffectState::Committed, true)])),
        supports_status_query: true };
    let spine = new_with_host(Box::new(host), SqliteRunStore::open_in_memory().unwrap(), skills,
        BudgetLedger { step: 10, retrieval: 2, retry: 2, replan: 0 });
    let status = spine.start(RunRequest { run_id:"run1".into(), skill_id:"s".into(),
        task_spec: TaskSpec { goal:"g".into(), inputs: serde_json::json!({}) } }).await;
    assert!(matches!(status, QuiescentRunStatus::Completed), "got {status:?}");
}
```

The implementer adds the remaining two scenario tests in the same style (Unknown→WaitingForHuman; tool-absent→re-prepare→StepExhausted), each asserting status + a `store.read_trace` invariant where applicable.

- [ ] **Step 3: Run the full fault matrix + whole workspace**

Run: `cargo test -p interpreter-runtime --test fault_injection`
Then: `cargo test`
Expected: PASS (existing SP1 + new SP-A crates green).

- [ ] **Step 4: Commit**

```bash
git add crates/interpreter-runtime/tests/fault_injection.rs
git commit -m "test(sp-a): end-to-end fault scenarios (retry, unknown→human, tool-gone)"
```

---

## §7 Coverage Map (fault matrix → task)

| §7 scenario | Task |
|---|---|
| 写库成功后网络超时 → Unknown | 8.1 `fault_write_then_crash_is_unknown` |
| 纯计算/只读崩溃 → 可重试 | 8.1 `fault_pure_node_crash_is_retryable` |
| 写节点工具完成、写回执前崩溃 → Unknown | 4.2 + 8.1 |
| 重试携带同一幂等键(脊柱侧) | 5.4 (key derived from identity) + 8.2 retry |
| 审批后参数被改 → 失效 | 5.3 `gate_matches_only_on_full_subject_equality_and_unexpired` |
| 审批挂起后恢复复用 prepared | 5.4 `prepare_awaiting_carries_prepared_invocation` + 7.2 suspend |
| prepare↔execute epoch 变 → 重 prepare | 5.4 `revalidate_rejects_on_epoch_drift` + 8.2 |
| 审批过期 → 不执行 | 5.3 gate `expires_at` check |
| Model/SubAgent 需审批 | 2.2 fingerprint + 5.3 |
| 伪造/篡改 ApprovalReceipt | 5.2 + 8.1 `fault_forged_approval_is_rejected` |
| Semantic 非 Pure → 拒 | 3.2 `rejects_semantic_with_side_effect` |
| 全部剩余 Suspended → WaitingForHuman | 7.2 `node_needing_approval_suspends_with_waiting_for_human` |
| 审计不含原始参数 | 2.5 `PreparedInvocationDigest` (store writes Started/Finished, not raw Prepared) |
| 多锁按序获取无死锁 | 5.1 `multi_lock_is_all_or_release` |
| Unknown + 不可查工具 → 人工 | 6.2 `unknown_without_query_goes_to_human` + 8.2 |
| postcondition 不达 → NeedsRecovery | 6.1 `needs_recovery_when_below_min` |
| Step 预算耗尽 → 终止 | 7.2 `step_budget_exhaustion_terminates` |

**Deferred to persistence phase (spec §8, NOT in this plan):** dynamic replan/GraphPatch + GraphReplanner + barrier; BudgetLease cross-process settle; RunStore optimistic concurrency; full `resume()` (v1 stubs it); TraceReplay/ReExecution replay engine (types exist; engine is a follow-up); concurrent (multi-thread) scheduling (v1 is serial). These are explicitly out of scope per the frozen spec's staging table.

---

## Reuse & Divergence Notes (read before Task 0)

- **Reuse:** `agent_runtime::intent::CapabilityAxis` (protocol `ExecNode.capability`, `CapabilityGrant`); `agent_runtime::skill::{SkillManifest, compute_checksum}` (extended with `steps` in Task 3.4); `rusqlite` is already a workspace dep (bundled).
- **Divergence (intentional):** the protocol defines its **own** `BudgetLedger`/`Termination` in `interpreter-protocol::budget` — do NOT reuse `agent_runtime::control::BudgetLedger` (it has `step/retrieval/retry_budget` + `spend_*` and a different `Termination`; semantics differ and it stays untouched for SP1's KernelController).
- **New deps to add:** `chrono` (UTC timestamps), `blake3` (hashing), `async-trait` (async trait methods) to both new crates; `rusqlite`/`tokio` to `interpreter-runtime`.
- **Async traits:** `SkillCompiler`/`Evaluator`/`RecoveryManager` are sync (no I/O); `NodeExecutor`/`Interpreter` are `#[async_trait]`.
