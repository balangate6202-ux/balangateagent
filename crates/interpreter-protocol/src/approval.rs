//! Approval subjects/receipts + multi-party effective policy — plan §A4/§A5.
//!
//! Approval is a signed *receipt* over a specific `ApprovalSubject` (NO token,
//! no hash-as-credential). The subject binds the exact invocation
//! (executor/args-value/grant/policy/idempotency hashes + generation + expiry);
//! `gate_admits` (runtime) is signed ∧ Approved ∧ subject-equal ∧ not-expired.
//!
//! `EffectivePolicyDecision` is the multi-party combine: Decision strictest-wins
//! (Deny>RequireApproval>Allow), mode strictest (Always>OncePerInvocation>
//! OncePerNode>Never), `risk_rule` strictest = triggers at the LOWEST risk
//! (AnyRisk>MediumOrAbove>HighOnly — NOT `max(min_risk)`), ttl = min over
//! requiring parties (plan §A4).

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::graph::{dur_secs, ApprovalMode};

/// Final policy outcome for an invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolicyDecision {
    Allow,
    RequireApproval,
    Deny,
}

/// Risk threshold at which approval is triggered. Strictness ordering:
/// `AnyRisk` > `MediumOrAbove` > `HighOnly` (lower trigger threshold = stricter).
/// Plan §A4: this REPLACES the reversed `max(min_risk)` semantics — a tenant's
/// "approve medium+" must not be loosened by a tool's "high only".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalRiskRule {
    AnyRisk,
    MediumOrAbove,
    HighOnly,
}

/// Where a value can flow that makes taint dangerous (plan §A4). Carried by
/// `ResolvedTool`/`ResolvedModel`; per-param sink mapping comes from tool metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SinkClass {
    StructuredData,
    FilePath,
    Sql,
    ShellCommand,
    Url,
    TradeInstruction,
    ModelSystemInstruction,
    ExternalDataEgress,
}

/// The effective approval policy after multi-party combine (only present when the
/// final decision is `RequireApproval`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveApprovalPolicy {
    pub mode: ApprovalMode,
    #[serde(with = "dur_secs")]
    pub ttl: Duration,
    pub risk_rule: ApprovalRiskRule,
    pub reasons: Vec<String>,
}

/// Per-party policy decisions feeding the combine. Each party contributes a
/// `PolicyDecision`; the SinkClass taint policy also contributes one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicySources {
    pub skill: PolicyDecision,
    pub system: PolicyDecision,
    pub tenant: PolicyDecision,
    pub user: PolicyDecision,
    pub tool: PolicyDecision,
    pub environment: PolicyDecision,
    /// Decision contributed by the SinkClass-keyed taint policy (plan §A4).
    pub taint: PolicyDecision,
}

/// The combined multi-party policy decision. `policy_hash =
/// canonical_hash(&EffectivePolicyDecision)` covers mode/ttl/risk_rule so any
/// party tightening invalidates a stale approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectivePolicyDecision {
    pub sources: PolicySources,
    pub final_decision: PolicyDecision,
    /// `Some` iff `final_decision == RequireApproval`.
    pub effective_approval: Option<EffectiveApprovalPolicy>,
}

/// The exact thing a user signs an approval over (plan §A5). Full equality of the
/// subject is required for `gate_admits` — any arg-value/grant/policy/generation
/// change produces a different subject and invalidates a prior signed approval.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalSubject {
    pub run_id: String,
    pub graph_revision: u32,
    pub node_id: String,
    /// Binds the invocation generation (not `attempt`) — technical retries reuse.
    pub invocation_generation: u32,
    /// `= canonical_hash(ExecutorIdentity)`; Tool/Model/SubAgent share one protocol.
    pub executor_fingerprint: String,
    pub normalized_args_hash: String,
    pub idempotency_key_hash: Option<String>,
    pub capability_grant_hash: String,
    pub policy_hash: String,
    pub expires_at: DateTime<Utc>,
}

/// A human's approval/deny decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalDecision {
    Approved,
    Denied,
}

/// A signed approval receipt bound to a specific subject (plan §A5: NO token).
/// Runtime loads the persisted subject by `approval_id`, verifies the signature,
/// and checks full subject equality + expiry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalReceipt {
    pub approval_id: String,
    pub subject: ApprovalSubject,
    pub decision: ApprovalDecision,
    pub approver_id: String,
    pub approved_at: DateTime<Utc>,
    /// Keyed-blake3 MAC over the subject + `key_id` for rotation.
    pub signature: String,
    pub signature_algorithm: String,
    pub key_id: String,
}

/// Redacted summary of a subject for surfacing to the trusted UI (no raw args).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalSubjectSummary {
    pub run_id: String,
    pub node_id: String,
    pub executor_fingerprint: String,
    pub normalized_args_hash: String,
    pub expires_at: DateTime<Utc>,
}

/// A request for human intervention (approval is one kind; a `Decision` request
/// is not necessarily an approval). Plan §A5: surfaced WITHOUT any token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HumanRequest {
    Approval {
        approval_id: String,
        subject_summary: ApprovalSubjectSummary,
    },
    Decision {
        invocation_id: String,
        reason: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::canonical_hash;

    #[test]
    fn effective_policy_decision_round_trip() {
        let decision = EffectivePolicyDecision {
            sources: PolicySources {
                skill: PolicyDecision::Allow,
                system: PolicyDecision::Allow,
                tenant: PolicyDecision::RequireApproval,
                user: PolicyDecision::Allow,
                tool: PolicyDecision::RequireApproval,
                environment: PolicyDecision::Allow,
                taint: PolicyDecision::Allow,
            },
            final_decision: PolicyDecision::RequireApproval,
            effective_approval: Some(EffectiveApprovalPolicy {
                mode: ApprovalMode::OncePerInvocation,
                ttl: Duration::from_secs(300),
                risk_rule: ApprovalRiskRule::MediumOrAbove,
                reasons: vec!["tenant".into(), "tool".into()],
            }),
        };
        let text = serde_json::to_string(&decision).unwrap();
        let back: EffectivePolicyDecision = serde_json::from_str(&text).unwrap();
        assert_eq!(decision, back);
    }

    #[test]
    fn subject_value_change_changes_hash() {
        let mut subject = ApprovalSubject {
            run_id: "r".into(),
            graph_revision: 1,
            node_id: "n".into(),
            invocation_generation: 0,
            executor_fingerprint: "ef".into(),
            normalized_args_hash: "args100".into(),
            idempotency_key_hash: None,
            capability_grant_hash: "g".into(),
            policy_hash: "p".into(),
            expires_at: Utc::now(),
        };
        let h1 = canonical_hash(&subject).unwrap();
        subject.normalized_args_hash = "args100000".into();
        let h2 = canonical_hash(&subject).unwrap();
        assert_ne!(h1, h2);
    }
}
