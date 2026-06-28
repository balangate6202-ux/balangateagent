//! Executor identity, prepared invocations, receipts — spec §2.3, plan §A2/§A5/§A6.
//!
//! `prepare()` produces a `PreparedInvocation` carrying REAL bound values, the
//! resolver's `CapabilityGrant`, the combined `EffectivePolicyDecision`, resolved
//! resource claims and TOCTOU anchors (epochs/expiry/`prepared_hash`). The
//! scheduler uses it to lock/check-approval before `execute()`. `attempt` lives on
//! the request/receipt, never in `InvocationIdentity` (else every retry would be a
//! new side effect, losing idempotency protection — plan §A6).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::approval::{ApprovalSubject, EffectivePolicyDecision};
use crate::data::DataEnvelope;
use crate::graph::{ExecNode, ResolvedResourceClaim, SideEffectClass};
use crate::traits::CapabilityGrant;

/// Confirmed side-effect state of an invocation (spec §2.3). The hard boundary
/// for "touches real money": retry/compensate decisions key on this.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EffectState {
    None,
    Prepared,
    Committed,
    Unknown,
}

/// Logical invocation identity — `attempt` is deliberately NOT a field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvocationIdentity {
    pub run_id: String,
    pub graph_revision: u32,
    pub node_id: String,
    pub execution_generation: u32,
}

/// Concrete tool identity (resolved). Used inside `ExecutorTarget`/`ExecutorIdentity`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolIdentity {
    pub id: String,
    pub version: String,
}

/// Concrete model identity (resolved).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelIdentity {
    pub provider: String,
    pub model: String,
    pub config_hash: String,
}

/// Concrete sub-agent profile identity (resolved).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProfileIdentity {
    pub profile_id: String,
    pub version: String,
}

/// Resolution target by node kind (plan §A2). Dispatched in `prepare()` BEFORE
/// resolving so Semantic never touches the tool resolver.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutorTarget {
    Tool(ToolIdentity),
    Model(ModelIdentity),
    SubAgent(AgentProfileIdentity),
}

/// Executor identity carried by a receipt/digest (spec §2.3). For `SubAgent` the
/// concrete child run id is known only at execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecutorIdentity {
    Tool { id: String, version: String },
    Model { provider: String, model: String, config_hash: String },
    SubAgent { child_run_id: String },
}

/// Prepare-phase request (plan §A6/§A14). Carries real `task_inputs` and
/// `upstream` envelopes plus the policy-source inputs the resolver/policy need.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrepareRequest {
    pub run_id: String,
    pub graph_revision: u32,
    pub node: ExecNode,
    pub attempt: u32,
    /// Resolved from the stored `TaskSpec`.
    pub task_inputs: serde_json::Value,
    /// Completed upstream nodes' output envelopes, keyed by node id.
    pub upstream: std::collections::BTreeMap<String, DataEnvelope>,
    pub execution_generation: u32,
    /// Current policy/authority epochs (TOCTOU anchors the resolver/policy stamp).
    pub policy_epoch: u64,
    pub authority_epoch: u64,
}

/// The fully prepared invocation (plan §A6). `prepared_hash` covers ALL fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedInvocation {
    pub identity: InvocationIdentity,
    pub executor: ExecutorTarget,
    /// REAL bound values (not names).
    pub normalized_args: serde_json::Value,
    pub normalized_args_hash: String,
    pub grant: CapabilityGrant,
    pub capability_grant_hash: String,
    pub policy_decision: EffectivePolicyDecision,
    pub policy_hash: String,
    pub resolved_resource_claims: Vec<ResolvedResourceClaim>,
    /// `Some` for Reversible/Irreversible = `canonical_hash(&identity)`; stable
    /// across technical retries, changes only when generation bumps.
    pub idempotency_key: Option<String>,
    pub approval_subject: Option<ApprovalSubject>,
    pub prepared_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub policy_epoch: u64,
    pub authority_epoch: u64,
    pub prepared_hash: String,
}

impl PreparedInvocation {
    /// The stable invocation id shared by `InvocationStarted` and the
    /// `ExecutionReceipt`, so `recover_effect_state` can pair them. Derived from
    /// the logical identity (`InvocationIdentity`, NOT the `ExecutorIdentity`),
    /// matching the store's `invocation_id_of`. This is the single source of
    /// truth for `invocation_id` across the executor, store, and all host
    /// `ToolHost` implementations.
    pub fn invocation_id(&self) -> Result<String, crate::hash::CanonicalizationError> {
        crate::hash::canonical_hash(&self.identity)
    }
}

/// Transient vs permanent prepare failure (spec §2.3): resolver/policy/secret
/// store hiccup ≠ missing capability.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrepareError {
    Transient(String),
    Permanent(String),
}

/// Result of `prepare()` (plan §A6). `AwaitingApproval` carries the persisted
/// prepared invocation so resume never re-prepares (could swap tool/args).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrepareResult {
    Ready(PreparedInvocation),
    AwaitingApproval {
        approval_id: String,
        prepared: PreparedInvocation,
    },
    CapabilityMissing {
        capability_ref: String,
        detail: String,
    },
    Denied {
        reason: String,
    },
    Failed(PrepareError),
}

/// Structured execution error (spec §10 — defined in SP-A).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionError {
    pub kind: String,
    pub message: String,
    pub retriable: bool,
}

/// Execution-phase outcome only (spec §2.3). Missing-capability/denied/awaiting
/// belong to `PrepareResult`, not here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeOutcome {
    Success(DataEnvelope),
    SchemaViolation { detail: String },
    ExecutionError(ExecutionError),
}

/// SubAgent receipt — a child run may mix effect states across sub-calls; any
/// required sub-call `Unknown` forces the parent into recovery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubAgentExecutionSummary {
    pub child_run_id: String,
    pub status: String,
    pub receipt_ids: Vec<String>,
    pub unresolved_effects: Vec<String>,
}

/// Receipt left by `execute()`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionReceipt {
    pub invocation_id: String,
    pub executor: ExecutorIdentity,
    pub attempt: u32,
    pub idempotency_key: Option<String>,
    pub effect_state: EffectState,
    pub outcome: NodeOutcome,
    pub sub: Option<SubAgentExecutionSummary>,
}

/// Effect-state recovery query key (used by `RunStore::recover_effect_state`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectQuery {
    pub side_effect: SideEffectClass,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::canonical_hash;

    #[test]
    fn invocation_identity_idempotency_key_stable_per_generation() {
        let id0 = InvocationIdentity {
            run_id: "r".into(),
            graph_revision: 1,
            node_id: "n".into(),
            execution_generation: 0,
        };
        // Same generation → same key; attempt is not in identity.
        assert_eq!(
            canonical_hash(&id0).unwrap(),
            canonical_hash(&id0.clone()).unwrap()
        );
        let id1 = InvocationIdentity {
            execution_generation: 1,
            ..id0.clone()
        };
        assert_ne!(canonical_hash(&id0).unwrap(), canonical_hash(&id1).unwrap());
    }

    #[test]
    fn executor_target_round_trip() {
        let target = ExecutorTarget::Model(ModelIdentity {
            provider: "local".into(),
            model: "llama".into(),
            config_hash: "cfg".into(),
        });
        let text = serde_json::to_string(&target).unwrap();
        let back: ExecutorTarget = serde_json::from_str(&text).unwrap();
        assert_eq!(target, back);
    }
}
