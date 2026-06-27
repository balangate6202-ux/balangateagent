//! Failure classification + recovery intents — spec §2.5, plan §A8/§A13.
//!
//! `RecoveryManager` returns an *intent* (`RecoveryAction`); any action touching
//! the outside world (Query/Commit/Rollback/Compensate) is wrapped into a
//! `RecoveryInvocation` and run through the standard pipeline (prepare→policy→
//! approval→lock→WAL→execute), leaving its own receipt — never a back door
//! around the audit/security layers. `PendingRecovery` persists across crashes so
//! a `Planned`-but-not-`Started` recovery is re-dispatched on resume (plan §A8).

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::budget::Termination;
use crate::graph::{dur_secs, ExecNode};
use crate::invocation::{ExecutionError, ExecutionReceipt};
use crate::traits::{GraphError, ResolvedTool};

/// How a step failed (drives the recovery table).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailureClass {
    SchemaViolation(String),
    ToolError(ExecutionError),
    CapabilityMissing,
    InsufficientEvidence(String),
    PreconditionFailed(String),
    PostconditionFailed(String),
    GraphInvalid(GraphError),
}

/// Evidence that a step passed (carried by `Verdict::Pass`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepEvidence {
    pub node_id: String,
    pub output_hash: String,
    pub postconditions_passed: bool,
}

/// The evaluator's verdict for a finished step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    Pass(StepEvidence),
    NeedsRecovery(FailureClass),
    Block,
    Terminate(Termination),
}

/// A recovery intent. Effect-state operations (Query/Commit/Rollback/Compensate)
/// run through the standard pipeline as a `RecoveryInvocation`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecoveryAction {
    /// Only when `EffectState=None`.
    RetrySameNode {
        #[serde(with = "dur_secs")]
        delay: Duration,
        reuse_idempotency_key: bool,
    },
    /// `Unknown` → query the real side-effect status (through the pipeline).
    QueryInvocationStatus { invocation_id: String },
    /// `Prepared` → commit (through the pipeline).
    CommitPrepared { invocation_id: String },
    /// `Prepared` → rollback (through the pipeline).
    RollbackPrepared { invocation_id: String },
    /// `Committed` → compensate (through the pipeline; never retry). Only when a
    /// `compensation_ref` is available; else `RequestHumanDecision`.
    Compensate {
        invocation_id: String,
        compensation_ref: String,
    },
    /// `Unknown`/high-risk → human.
    RequestHumanDecision { reason: String },
    ResolveAlternative,
    Reretrieve,
    Terminate(Termination),
}

/// The class of pipeline-routed recovery operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecoveryOperationKind {
    QueryStatus,
    CommitPrepared,
    RollbackPrepared,
    Compensate,
}

/// A recovery operation wrapped as a normal invocation (plan §A13).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryInvocation {
    pub parent_invocation_id: String,
    pub kind: RecoveryOperationKind,
    pub capability_ref: String,
}

/// Tool-specific recovery capabilities resolved for a node, passed into the
/// recovery decision (plan §A8 `RecoveryContext.tool_recovery`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedToolRecovery {
    pub supports_status_query: bool,
    pub supports_rollback: bool,
    pub supports_commit_prepared: bool,
    pub compensation_ref: Option<String>,
}

/// Inputs to a recovery decision (effect state visible via `receipt`).
#[derive(Clone, Debug)]
pub struct RecoveryContext<'a> {
    pub node: &'a ExecNode,
    pub attempt: u32,
    pub failure: &'a FailureClass,
    pub receipt: Option<&'a ExecutionReceipt>,
    pub alternatives: &'a [ResolvedTool],
    pub history: &'a [RecoveryAction],
    pub graph_revision: u32,
    pub is_required_output: bool,
    pub tool_recovery: Option<&'a ResolvedToolRecovery>,
}

/// Dispatch state of a persisted pending recovery (plan §A8 crash scan).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecoveryDispatchState {
    Planned,
    Started,
    Finished,
    Suspended,
}

/// A recovery transition durably recorded so a crash mid-recovery is recoverable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRecovery {
    pub recovery_id: String,
    pub parent_node_id: String,
    pub action: RecoveryAction,
    pub state: RecoveryDispatchState,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_action_round_trip() {
        let action = RecoveryAction::RetrySameNode {
            delay: Duration::from_secs(5),
            reuse_idempotency_key: true,
        };
        let text = serde_json::to_string(&action).unwrap();
        assert!(text.contains("\"delay\":5"));
        let back: RecoveryAction = serde_json::from_str(&text).unwrap();
        assert_eq!(action, back);
    }

    #[test]
    fn pending_recovery_round_trip() {
        let pending = PendingRecovery {
            recovery_id: "rec1".into(),
            parent_node_id: "n1".into(),
            action: RecoveryAction::QueryInvocationStatus {
                invocation_id: "inv1".into(),
            },
            state: RecoveryDispatchState::Planned,
        };
        let text = serde_json::to_string(&pending).unwrap();
        let back: PendingRecovery = serde_json::from_str(&text).unwrap();
        assert_eq!(pending, back);
    }
}
