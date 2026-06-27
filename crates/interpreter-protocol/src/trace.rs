//! Audit trace envelope + events — spec §2.6.
//!
//! `commit_seq` is the authoritative per-run monotone event order covering ALL
//! persisted events (write-ahead so a crash window is locatable). Audit stores
//! only fingerprints/digests/refs — `PreparedInvocationDigest` is the REDACTED
//! form of a prepared invocation (no raw `normalized_args`, which may hold
//! API keys / PII / account ids / file contents).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::approval::{ApprovalReceipt, ApprovalSubject};
use crate::invocation::{ExecutionReceipt, ExecutorIdentity, InvocationIdentity};

/// Phase of a serialized decision (for `LogicalOrder`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecisionPhase {
    Prepare,
    Execute,
    Evaluate,
    Recover,
}

/// What kind of decision was committed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecisionKind {
    Proceed,
    Pass,
    NeedsRecovery,
    Block,
    Terminate,
    AwaitApproval,
    ApprovalAdmitted,
    ApprovalRejected,
}

/// Comparison/display ordering of a logical event (not the authoritative order).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalOrder {
    pub graph_revision: u32,
    pub topo_rank: u32,
    pub node_id: String,
    pub attempt: u32,
    pub phase: DecisionPhase,
}

/// Redacted prepared-invocation digest for audit (spec §2.6: NO raw args).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedInvocationDigest {
    pub identity: InvocationIdentity,
    pub executor: ExecutorIdentity,
    pub normalized_args_hash: String,
    pub prepared_hash: String,
    pub resource_keys: Vec<String>,
    pub approval_subject: Option<ApprovalSubject>,
}

/// A persisted trace event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TraceEvent {
    InvocationPrepared(PreparedInvocationDigest),
    InvocationStarted { invocation_id: String },
    InvocationFinished(ExecutionReceipt),
    Decision(DecisionKind),
    ApprovalRequested(ApprovalSubject),
    ApprovalResolved(ApprovalReceipt),
}

/// Unified event envelope: `commit_seq` covers all persisted events, per-run
/// monotone (write-ahead → crash windows are locatable).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceEnvelope {
    pub run_id: String,
    pub commit_seq: u64,
    pub at: DateTime<Utc>,
    pub logical_order: Option<LogicalOrder>,
    pub event: TraceEvent,
}

/// A coarse classification of an execution event (for higher-level views).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecEvent {
    Prepared,
    Started,
    Finished,
    Decided,
    ApprovalRequested,
    ApprovalResolved,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trace_envelope_round_trip() {
        let envelope = TraceEnvelope {
            run_id: "r".into(),
            commit_seq: 42,
            at: Utc::now(),
            logical_order: Some(LogicalOrder {
                graph_revision: 1,
                topo_rank: 0,
                node_id: "n".into(),
                attempt: 0,
                phase: DecisionPhase::Prepare,
            }),
            event: TraceEvent::InvocationStarted {
                invocation_id: "inv".into(),
            },
        };
        let text = serde_json::to_string(&envelope).unwrap();
        let back: TraceEnvelope = serde_json::from_str(&text).unwrap();
        assert_eq!(envelope, back);
    }
}
