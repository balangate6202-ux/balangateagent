//! Run lifecycle: requests, snapshots, quiescent status, external events — spec
//! §2.5/§2.6, plan §A14.
//!
//! The interpreter runs to a *quiescent point* and returns `QuiescentRunStatus`
//! (`RunStatus::Running` never appears as a return value). `RunSnapshot` is the
//! store-backed, read-only view used by `status()` and to rebuild context on
//! `resume`. `RuntimeFeatures` gates which node kinds are accepted at structure
//! validation — v1 = {Deterministic, Semantic}; a SubAgent node is rejected
//! (plan scope / coverage map).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::approval::{ApprovalReceipt, HumanRequest};
use crate::budget::{BudgetLedger, Termination};
use crate::graph::{NodeKind, NodeState};
use crate::recovery::PendingRecovery;

/// Replay semantics (spec §2.5). Both DEFERRED behaviorally in v1 (types exist).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplayMode {
    TraceReplay,
    ReExecution,
}

/// Status of a run at a quiescent point (`Running` deliberately absent — plan §A14).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuiescentRunStatus {
    Completed,
    WaitingForHuman { requests: Vec<HumanRequest> },
    PartiallyCompleted,
    Failed(Termination),
    Cancelled,
}

/// A lightweight run status (for listings / quick polls).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunStatusLite {
    Running,
    Completed,
    WaitingForHuman,
    PartiallyCompleted,
    Failed,
    Cancelled,
}

/// Result of a cancel request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CancelResult {
    Cancelled,
    AlreadyTerminal,
    NotFound,
}

/// A request to start a run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRequest {
    pub run_id: String,
    pub skill_id: String,
    pub task_spec: serde_json::Value,
}

/// Store-backed snapshot of a run (states + budget + suspensions + pending
/// recoveries) — used by `status()` and to rebuild resume context (plan §A14).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunSnapshot {
    pub run_id: String,
    pub graph_revision: u32,
    pub node_states: BTreeMap<String, NodeState>,
    pub budget: BudgetLedger,
    /// Node ids currently suspended (awaiting human/approval).
    pub suspensions: Vec<String>,
    pub pending_recoveries: Vec<PendingRecovery>,
}

/// An external event handed to `resume` (approval response and/or human decision).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalEvent {
    pub approval: Option<ApprovalReceipt>,
    pub human_decision: Option<String>,
}

/// Runtime capability gate — which node kinds the runtime accepts at structure
/// validation. v1 = {Deterministic, Semantic} (SubAgent rejected).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeFeatures {
    pub supported_node_kinds: BTreeSet<NodeKind>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiescent_status_round_trip() {
        let status = QuiescentRunStatus::WaitingForHuman {
            requests: vec![HumanRequest::Decision {
                invocation_id: "inv".into(),
                reason: "review".into(),
            }],
        };
        let text = serde_json::to_string(&status).unwrap();
        let back: QuiescentRunStatus = serde_json::from_str(&text).unwrap();
        assert_eq!(status, back);
    }

    #[test]
    fn runtime_features_v1_excludes_subagent() {
        let mut kinds = BTreeSet::new();
        kinds.insert(NodeKind::Deterministic);
        kinds.insert(NodeKind::Semantic);
        let features = RuntimeFeatures {
            supported_node_kinds: kinds,
        };
        assert!(features.supported_node_kinds.contains(&NodeKind::Deterministic));
        assert!(!features.supported_node_kinds.contains(&NodeKind::SubAgent));
        let text = serde_json::to_string(&features).unwrap();
        let back: RuntimeFeatures = serde_json::from_str(&text).unwrap();
        assert_eq!(features, back);
    }
}
