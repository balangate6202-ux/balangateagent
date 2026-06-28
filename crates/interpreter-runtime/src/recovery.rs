//! `DefaultRecoveryManager` + `RecoveryRunner` — the recovery decision-maker and
//! the pipeline-routed recovery dispatcher (Tasks 6.2 + 6.3, contract A13).
//!
//! ## `DefaultRecoveryManager` (6.2) — EffectState-first, metadata-driven
//! `recover(ctx, failure) -> RecoveryAction` decides what to do about a failed
//! step. It is **EffectState-first**: the confirmed side-effect state of the
//! invocation (`ctx.receipt.effect_state`) gates everything, because retrying or
//! compensating real-world money keys on whether the effect actually happened.
//! The capability metadata that drives Committed/Prepared/Unknown branches comes
//! from `ctx.tool_recovery` ([`ResolvedToolRecovery`]) — there is NEVER a
//! hardcoded `"compensate"` string; a `Compensate` is only proposed when a real
//! `compensation_ref` is present, otherwise the decision is `RequestHumanDecision`.
//!
//! The manager only PROPOSES an action; the AUTHORITATIVE budget consume happens
//! in the store/runner (contract A8 — the interpreter holds no in-memory budget).
//! The protocol `RecoveryManager::recover` signature carries no budget, so the
//! budget-aware branches ("retry if retry budget remains else Terminate") need a
//! budget view: this `DefaultRecoveryManager` is constructed per-decision with a
//! SNAPSHOT of the authoritative `BudgetLedger` (from `store.snapshot().budget`),
//! used read-only to choose between the primary path and `Terminate`. The store
//! still performs the real decrement when the action is committed.
//!
//! ## `RecoveryRunner` (6.3) — recovery ops through the SAME pipeline
//! Query/Commit/Rollback/Compensate are NOT bare state edits: each becomes a
//! `RecoveryInvocation` run through prepare→policy→approval→lock→WAL→execute,
//! leaving its OWN [`ExecutionReceipt`]. The WAL-start error propagates with `?`
//! (never `.ok()`): if `commit_invocation_start` fails, `execute` is NEVER called
//! — no external action without a durable WAL-start. A lock conflict yields
//! `DispatchOutcome::Busy` (NOT a fake receipt). If `execute` succeeded but the
//! result tx failed, the runner surfaces `RecoveryRunError::ResultPersistenceUnknown`
//! (external action happened but the result is not durably recorded — never
//! swallowed). Recovery dispatch state walks Planned→Started→Finished.

use std::collections::BTreeMap;
use std::time::Duration;

use interpreter_protocol::approval::HumanRequest;
use interpreter_protocol::budget::{BudgetDelta, BudgetLedger, Termination};
use interpreter_protocol::graph::{ExecNode, NodeKind, NodeState, SideEffectClass};
use interpreter_protocol::invocation::{
    EffectState, PrepareRequest, PrepareResult, PreparedInvocation,
};
use interpreter_protocol::recovery::{
    FailureClass, RecoveryAction, RecoveryContext, RecoveryDispatchState, RecoveryInvocation,
    RecoveryOperationKind,
};
use interpreter_protocol::trace::DecisionKind;
use interpreter_protocol::traits::{
    DispatchOutcome, NodeExecutor, RecoveryManager, RecoveryRunError, RunStore,
};

use crate::executor::{DefaultNodeExecutor, ModelHost, ToolHost};
use crate::locks::{LockError, LockTable};

// ---------------------------------------------------------------------------
// 6.2 — DefaultRecoveryManager
// ---------------------------------------------------------------------------

/// The default recovery decision-maker (Task 6.2). Holds a read-only SNAPSHOT of
/// the authoritative budget so it can choose between a budget-consuming action and
/// `Terminate`; the real decrement is the store's job (contract A8).
#[derive(Clone, Copy, Debug)]
pub struct DefaultRecoveryManager {
    budget: BudgetLedger,
}

impl DefaultRecoveryManager {
    /// Construct from the current authoritative budget snapshot (per-decision).
    pub fn new(budget: BudgetLedger) -> Self {
        Self { budget }
    }
}

impl RecoveryManager for DefaultRecoveryManager {
    fn recover(&self, ctx: &RecoveryContext, failure: &FailureClass) -> RecoveryAction {
        // EffectState-first: the confirmed side-effect state gates everything. No
        // receipt ⇒ no confirmed effect ⇒ treat as `None`.
        let effect_state = ctx
            .receipt
            .map(|receipt| receipt.effect_state)
            .unwrap_or(EffectState::None);

        let invocation_id = ctx
            .receipt
            .map(|receipt| receipt.invocation_id.clone())
            .unwrap_or_default();

        match effect_state {
            // Committed: a real effect happened. NEVER retry. Compensate ONLY when a
            // real compensation capability exists; else escalate to a human (no
            // hardcoded "compensate" string).
            EffectState::Committed => match compensation_ref(ctx) {
                Some(compensation_ref) => RecoveryAction::Compensate {
                    invocation_id,
                    compensation_ref,
                },
                None => RecoveryAction::RequestHumanDecision {
                    reason: "committed, no compensation capability".to_string(),
                },
            },

            // Prepared (two-phase): roll back if possible, else commit-forward if
            // possible, else a human decides.
            EffectState::Prepared => {
                if supports_rollback(ctx) {
                    RecoveryAction::RollbackPrepared { invocation_id }
                } else if supports_commit_prepared(ctx) {
                    RecoveryAction::CommitPrepared { invocation_id }
                } else {
                    RecoveryAction::RequestHumanDecision {
                        reason: "prepared, neither rollback nor commit capability".to_string(),
                    }
                }
            }

            // Unknown: query the real side-effect status if the tool can; else a
            // human must decide (we must not retry or compensate blind).
            EffectState::Unknown => {
                if supports_status_query(ctx) {
                    RecoveryAction::QueryInvocationStatus { invocation_id }
                } else {
                    RecoveryAction::RequestHumanDecision {
                        reason: "unknown effect, not queryable".to_string(),
                    }
                }
            }

            // None: no real effect yet — safe to branch on the failure class.
            EffectState::None => self.recover_no_effect(ctx, failure),
        }
    }
}

impl DefaultRecoveryManager {
    /// Recovery branch when no real effect occurred (`EffectState::None`). Safe to
    /// retry / re-resolve / re-retrieve because nothing touched the outside world.
    fn recover_no_effect(
        &self,
        ctx: &RecoveryContext,
        failure: &FailureClass,
    ) -> RecoveryAction {
        match failure {
            // A transient tool error → retry the SAME node, reusing the idempotency
            // key (it is the same logical attempt). Permanent → resolve an
            // alternative tool, else re-retrieve, else terminate.
            FailureClass::ToolError(err) => {
                if err.retriable {
                    if self.budget.retry > 0 {
                        RecoveryAction::RetrySameNode {
                            delay: Duration::from_secs(0),
                            reuse_idempotency_key: true,
                        }
                    } else {
                        terminate("retry budget exhausted")
                    }
                } else {
                    self.resolve_alt_or_reretrieve(ctx)
                }
            }

            // Missing capability → another tool may satisfy it; else re-retrieve.
            FailureClass::CapabilityMissing => self.resolve_alt_or_reretrieve(ctx),

            // Schema violation: retry the SAME node WITHOUT reusing the idempotency
            // key — the model gets the schema error fed back to correct itself, so
            // this is a fresh logical attempt.
            FailureClass::SchemaViolation(_) => {
                if self.budget.retry > 0 {
                    RecoveryAction::RetrySameNode {
                        delay: Duration::from_secs(0),
                        reuse_idempotency_key: false,
                    }
                } else {
                    terminate("retry budget exhausted")
                }
            }

            // Evidence/condition failures: the inputs were insufficient — re-retrieve
            // fresh context if the retrieval budget allows, else terminate.
            FailureClass::PostconditionFailed(_)
            | FailureClass::PreconditionFailed(_)
            | FailureClass::InsufficientEvidence(_) => {
                if self.budget.retrieval > 0 {
                    RecoveryAction::Reretrieve
                } else {
                    terminate("retrieval budget exhausted")
                }
            }

            // A structurally invalid graph is unrecoverable in v1 (no replan).
            FailureClass::GraphInvalid(_) => terminate("graph invalid (no v1 replan)"),
        }
    }

    /// Permanent-tool / capability-missing path: prefer an alternative tool, else
    /// re-retrieve fresh context, else terminate.
    fn resolve_alt_or_reretrieve(&self, ctx: &RecoveryContext) -> RecoveryAction {
        if !ctx.alternatives.is_empty() {
            RecoveryAction::ResolveAlternative
        } else if self.budget.retrieval > 0 {
            RecoveryAction::Reretrieve
        } else {
            terminate("no alternative and retrieval budget exhausted")
        }
    }
}

/// An `Unrecoverable` terminate with a reason.
fn terminate(reason: &str) -> RecoveryAction {
    RecoveryAction::Terminate(Termination::Unrecoverable(reason.to_string()))
}

fn compensation_ref(ctx: &RecoveryContext) -> Option<String> {
    ctx.tool_recovery
        .and_then(|tr| tr.compensation_ref.clone())
}

fn supports_rollback(ctx: &RecoveryContext) -> bool {
    ctx.tool_recovery.map(|tr| tr.supports_rollback).unwrap_or(false)
}

fn supports_commit_prepared(ctx: &RecoveryContext) -> bool {
    ctx.tool_recovery
        .map(|tr| tr.supports_commit_prepared)
        .unwrap_or(false)
}

fn supports_status_query(ctx: &RecoveryContext) -> bool {
    ctx.tool_recovery
        .map(|tr| tr.supports_status_query)
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// 6.3 — RecoveryRunner
// ---------------------------------------------------------------------------

/// Runs a `RecoveryInvocation` through the SAME pipeline a normal node uses
/// (prepare→policy→approval→lock→WAL→execute), leaving its own receipt (A13).
pub struct RecoveryRunner<'a, T: ToolHost, M: ModelHost> {
    executor: &'a DefaultNodeExecutor<T, M>,
    store: &'a dyn RunStore,
}

impl<'a, T: ToolHost, M: ModelHost> RecoveryRunner<'a, T, M> {
    /// Wire the runner over an executor + store (both borrowed; the runner is a
    /// thin orchestrator, it owns nothing).
    pub fn new(executor: &'a DefaultNodeExecutor<T, M>, store: &'a dyn RunStore) -> Self {
        Self { executor, store }
    }

    /// Dispatch one recovery op through the full pipeline.
    ///
    /// Returns:
    /// - `Ok(Ran(receipt))` — the op ran and its result is durably recorded.
    /// - `Ok(Busy)` — a lock conflict (NOT a fake receipt); caller re-dispatches later.
    /// - `Ok(Suspended(human))` — prepare needs human approval.
    /// - `Ok(PrepareFailed(detail))` — prepare was not Ready (and not approval).
    /// - `Err(Store(..))` — WAL-start failed; `execute` was NEVER called.
    /// - `Err(ResultPersistenceUnknown)` — `execute` ran but the result tx failed.
    pub async fn run(
        &self,
        run_id: &str,
        op: &RecoveryInvocation,
        recovery_id: &str,
        locks: &LockTable,
    ) -> Result<DispatchOutcome, RecoveryRunError> {
        // The synthetic node id for this recovery op (stable per parent + kind). The
        // op has no node id of its own; this is its identity through the pipeline.
        let node_id = recovery_node_id(op);

        // (1) Prepare the recovery op through the standard pipeline.
        let prepared = match self.executor.prepare(&recovery_prepare_request(run_id, op)).await {
            PrepareResult::Ready(prepared) => prepared,
            PrepareResult::AwaitingApproval { approval_id, prepared } => {
                // An approval-gated recovery op suspends WITHOUT touching the world.
                let human = approval_human_request(&approval_id, &prepared);
                return Ok(DispatchOutcome::Suspended(human));
            }
            other => {
                return Ok(DispatchOutcome::PrepareFailed(format!("{other:?}")));
            }
        };

        // (2)-(7) inside the lock so the hold is guaranteed released on every path.
        // A lock conflict is a scheduling outcome (Busy), never a fake receipt.
        let lock_outcome = locks
            .with_claims(
                &prepared.prepared_hash,
                &prepared.resolved_resource_claims,
                || async {
                    self.run_locked(run_id, &node_id, recovery_id, &prepared).await
                },
            )
            .await;

        match lock_outcome {
            Ok(result) => result,
            Err(LockError::Conflict { .. }) => Ok(DispatchOutcome::Busy),
        }
    }

    /// The locked body: revalidate → WAL-start (`?`) → execute → WAL-result.
    async fn run_locked(
        &self,
        run_id: &str,
        node_id: &str,
        recovery_id: &str,
        prepared: &PreparedInvocation,
    ) -> Result<DispatchOutcome, RecoveryRunError> {
        // (3) TOCTOU re-check after the lock. On drift, do NOT execute — surface it
        // as a PrepareFailed so the caller bumps generation + re-prepares.
        if let Err(stale) = self.executor.revalidate(prepared).await {
            return Ok(DispatchOutcome::PrepareFailed(format!("revalidate: {stale:?}")));
        }

        // (4) WAL-start FIRST, with `?` (never `.ok()`): no external action before
        // the start is durable. A failure here means `execute` is NEVER called.
        self.store
            .commit_invocation_start(run_id, prepared)
            .map_err(RecoveryRunError::Store)?;

        // (5) Mark the recovery dispatch Started (Planned→Started) before execute.
        self.store
            .set_recovery_state(run_id, recovery_id, RecoveryDispatchState::Started)
            .map_err(RecoveryRunError::Store)?;

        // (6) Execute the recovery op — leaves its OWN receipt.
        let receipt = self.executor.execute(prepared).await;

        // (7) Persist the result in the SAME-tx contract. If THIS fails, the
        // external action already happened but the result is not durably recorded —
        // surface ResultPersistenceUnknown, never swallow it.
        match self.store.commit_invocation_result(
            run_id,
            node_id,
            &receipt,
            DecisionKind::Proceed,
            NodeState::Done,
            &BudgetDelta {
                step: 0,
                retrieval: 0,
                retry: 0,
                replan: 0,
            },
        ) {
            Ok(()) => {
                // Started→Finished after the result tx commits.
                self.store
                    .set_recovery_state(run_id, recovery_id, RecoveryDispatchState::Finished)
                    .map_err(RecoveryRunError::Store)?;
                Ok(DispatchOutcome::Ran(receipt))
            }
            Err(_source) => Err(RecoveryRunError::ResultPersistenceUnknown),
        }
    }
}

/// The stable synthetic node id a recovery op flows through the pipeline under.
fn recovery_node_id(op: &RecoveryInvocation) -> String {
    let kind = match op.kind {
        RecoveryOperationKind::QueryStatus => "query",
        RecoveryOperationKind::CommitPrepared => "commit",
        RecoveryOperationKind::RollbackPrepared => "rollback",
        RecoveryOperationKind::Compensate => "compensate",
    };
    format!("__recovery::{}::{}", op.parent_invocation_id, kind)
}

/// Side-effect class of a recovery op: a Query is `ReadOnly`; Commit/Rollback/
/// Compensate touch real-world state (`Reversible` — they have their own
/// idempotency key + WAL pairing so a crash mid-op is recoverable by the op's OWN
/// SideEffectClass, per A8 crash scan).
fn recovery_side_effect(op: &RecoveryInvocation) -> SideEffectClass {
    match op.kind {
        RecoveryOperationKind::QueryStatus => SideEffectClass::ReadOnly,
        RecoveryOperationKind::CommitPrepared
        | RecoveryOperationKind::RollbackPrepared
        | RecoveryOperationKind::Compensate => SideEffectClass::Reversible,
    }
}

/// Build a `PrepareRequest` for a recovery op. It is a Deterministic (tool-backed)
/// node whose `capability_ref` is the op's recovery capability; it carries no task
/// inputs/upstream (the recovery capability acts on the parent invocation id).
fn recovery_prepare_request(run_id: &str, op: &RecoveryInvocation) -> PrepareRequest {
    let node = ExecNode {
        id: recovery_node_id(op),
        kind: NodeKind::Deterministic,
        capability: vec![],
        capability_ref: Some(op.capability_ref.clone()),
        inputs: vec![],
        output_schema: serde_json::json!({}),
        side_effect: recovery_side_effect(op),
        resource_claims: vec![],
        timeout: Duration::from_secs(60),
        criticality: interpreter_protocol::graph::NodeCriticality::Required,
        requires_approval: None,
        preconditions: vec![],
        postconditions: vec![],
        evaluator_ref: None,
    };
    PrepareRequest {
        run_id: run_id.to_string(),
        graph_revision: 0,
        node,
        attempt: 0,
        task_inputs: serde_json::json!({ "parent_invocation_id": op.parent_invocation_id }),
        upstream: BTreeMap::new(),
        execution_generation: 0,
        policy_epoch: 1,
        authority_epoch: 1,
    }
}

/// Build the human approval request for an approval-gated recovery op.
fn approval_human_request(approval_id: &str, prepared: &PreparedInvocation) -> HumanRequest {
    let summary = interpreter_protocol::approval::ApprovalSubjectSummary {
        run_id: prepared.identity.run_id.clone(),
        node_id: prepared.identity.node_id.clone(),
        executor_fingerprint: prepared.capability_grant_hash.clone(),
        normalized_args_hash: prepared.normalized_args_hash.clone(),
        expires_at: prepared.expires_at,
    };
    HumanRequest::Approval {
        approval_id: approval_id.to_string(),
        subject_summary: summary,
    }
}

#[cfg(test)]
mod manager_tests {
    use super::*;

    use interpreter_protocol::data::DataEnvelope;
    use interpreter_protocol::graph::{NodeCriticality, NodeKind, SideEffectClass};
    use interpreter_protocol::invocation::{
        ExecutionError, ExecutionReceipt, ExecutorIdentity, NodeOutcome,
    };
    use interpreter_protocol::recovery::ResolvedToolRecovery;

    // ---- builders ---------------------------------------------------------

    fn budget(retry: u32, retrieval: u32) -> BudgetLedger {
        BudgetLedger {
            step: 10,
            retrieval,
            retry,
            replan: 5,
        }
    }

    fn node() -> ExecNode {
        ExecNode {
            id: "n1".into(),
            kind: NodeKind::Deterministic,
            capability: vec![],
            capability_ref: Some("market.write".into()),
            inputs: vec![],
            output_schema: serde_json::json!({}),
            side_effect: SideEffectClass::Reversible,
            resource_claims: vec![],
            timeout: Duration::from_secs(30),
            criticality: NodeCriticality::Required,
            requires_approval: None,
            preconditions: vec![],
            postconditions: vec![],
            evaluator_ref: None,
        }
    }

    fn receipt(effect_state: EffectState) -> ExecutionReceipt {
        ExecutionReceipt {
            invocation_id: "inv-42".into(),
            executor: ExecutorIdentity::Tool {
                id: "tool.x".into(),
                version: "1".into(),
            },
            attempt: 0,
            idempotency_key: Some("idem".into()),
            effect_state,
            outcome: NodeOutcome::Success(DataEnvelope::trusted(
                serde_json::json!({}),
                vec![],
                vec![],
            )),
            sub: None,
        }
    }

    fn tool_recovery(
        status_query: bool,
        rollback: bool,
        commit_prepared: bool,
        compensation_ref: Option<&str>,
    ) -> ResolvedToolRecovery {
        ResolvedToolRecovery {
            supports_status_query: status_query,
            supports_rollback: rollback,
            supports_commit_prepared: commit_prepared,
            compensation_ref: compensation_ref.map(|s| s.to_string()),
        }
    }

    struct Ctx {
        node: ExecNode,
        receipt: ExecutionReceipt,
        alternatives: Vec<interpreter_protocol::traits::ResolvedTool>,
        history: Vec<RecoveryAction>,
        tool_recovery: Option<ResolvedToolRecovery>,
    }

    impl Ctx {
        fn ctx<'a>(&'a self, failure: &'a FailureClass) -> RecoveryContext<'a> {
            RecoveryContext {
                node: &self.node,
                attempt: 0,
                failure,
                receipt: Some(&self.receipt),
                alternatives: &self.alternatives,
                history: &self.history,
                graph_revision: 0,
                is_required_output: true,
                tool_recovery: self.tool_recovery.as_ref(),
            }
        }
    }

    fn ctx_for(
        effect_state: EffectState,
        tool_recovery: Option<ResolvedToolRecovery>,
        alternatives: Vec<interpreter_protocol::traits::ResolvedTool>,
    ) -> Ctx {
        Ctx {
            node: node(),
            receipt: receipt(effect_state),
            alternatives,
            history: vec![],
            tool_recovery,
        }
    }

    // ---- Committed --------------------------------------------------------

    #[test]
    fn committed_with_compensation_ref_compensates_that_ref() {
        let ctx = ctx_for(
            EffectState::Committed,
            Some(tool_recovery(false, false, false, Some("comp.refund"))),
            vec![],
        );
        let failure = FailureClass::ToolError(ExecutionError {
            kind: "k".into(),
            message: "m".into(),
            retriable: true,
        });
        let action = DefaultRecoveryManager::new(budget(5, 5)).recover(&ctx.ctx(&failure), &failure);
        assert_eq!(
            action,
            RecoveryAction::Compensate {
                invocation_id: "inv-42".into(),
                compensation_ref: "comp.refund".into(),
            }
        );
    }

    #[test]
    fn committed_without_compensation_ref_requests_human_not_fake_compensate() {
        let ctx = ctx_for(
            EffectState::Committed,
            Some(tool_recovery(true, true, true, None)),
            vec![],
        );
        let failure = FailureClass::ToolError(ExecutionError {
            kind: "k".into(),
            message: "m".into(),
            retriable: true,
        });
        let action = DefaultRecoveryManager::new(budget(5, 5)).recover(&ctx.ctx(&failure), &failure);
        match action {
            RecoveryAction::RequestHumanDecision { reason } => {
                assert!(reason.contains("compensation"));
            }
            other => panic!("expected RequestHumanDecision, got {other:?}"),
        }
        // Crucially NOT a Compensate.
        assert!(!matches!(
            DefaultRecoveryManager::new(budget(5, 5)).recover(&ctx.ctx(&failure), &failure),
            RecoveryAction::Compensate { .. }
        ));
    }

    // ---- Prepared ---------------------------------------------------------

    #[test]
    fn prepared_with_rollback_rolls_back() {
        let ctx = ctx_for(
            EffectState::Prepared,
            Some(tool_recovery(false, true, false, None)),
            vec![],
        );
        let failure = FailureClass::ToolError(ExecutionError {
            kind: "k".into(),
            message: "m".into(),
            retriable: true,
        });
        assert_eq!(
            DefaultRecoveryManager::new(budget(5, 5)).recover(&ctx.ctx(&failure), &failure),
            RecoveryAction::RollbackPrepared {
                invocation_id: "inv-42".into()
            }
        );
    }

    #[test]
    fn prepared_no_rollback_but_commit_commits() {
        let ctx = ctx_for(
            EffectState::Prepared,
            Some(tool_recovery(false, false, true, None)),
            vec![],
        );
        let failure = FailureClass::PostconditionFailed("/x".into());
        assert_eq!(
            DefaultRecoveryManager::new(budget(5, 5)).recover(&ctx.ctx(&failure), &failure),
            RecoveryAction::CommitPrepared {
                invocation_id: "inv-42".into()
            }
        );
    }

    #[test]
    fn prepared_no_capability_requests_human() {
        let ctx = ctx_for(
            EffectState::Prepared,
            Some(tool_recovery(false, false, false, None)),
            vec![],
        );
        let failure = FailureClass::PostconditionFailed("/x".into());
        assert!(matches!(
            DefaultRecoveryManager::new(budget(5, 5)).recover(&ctx.ctx(&failure), &failure),
            RecoveryAction::RequestHumanDecision { .. }
        ));
    }

    // ---- Unknown ----------------------------------------------------------

    #[test]
    fn unknown_with_status_query_queries() {
        let ctx = ctx_for(
            EffectState::Unknown,
            Some(tool_recovery(true, false, false, None)),
            vec![],
        );
        let failure = FailureClass::ToolError(ExecutionError {
            kind: "k".into(),
            message: "m".into(),
            retriable: true,
        });
        assert_eq!(
            DefaultRecoveryManager::new(budget(5, 5)).recover(&ctx.ctx(&failure), &failure),
            RecoveryAction::QueryInvocationStatus {
                invocation_id: "inv-42".into()
            }
        );
    }

    #[test]
    fn unknown_without_status_query_requests_human() {
        let ctx = ctx_for(
            EffectState::Unknown,
            Some(tool_recovery(false, true, true, Some("comp"))),
            vec![],
        );
        let failure = FailureClass::ToolError(ExecutionError {
            kind: "k".into(),
            message: "m".into(),
            retriable: true,
        });
        match DefaultRecoveryManager::new(budget(5, 5)).recover(&ctx.ctx(&failure), &failure) {
            RecoveryAction::RequestHumanDecision { reason } => {
                assert!(reason.contains("unknown"));
            }
            other => panic!("expected RequestHumanDecision, got {other:?}"),
        }
    }

    // ---- None / failure-class branches -----------------------------------

    #[test]
    fn none_transient_with_retry_budget_retries_reusing_idempotency_key() {
        let ctx = ctx_for(EffectState::None, None, vec![]);
        let failure = FailureClass::ToolError(ExecutionError {
            kind: "net".into(),
            message: "timeout".into(),
            retriable: true,
        });
        assert_eq!(
            DefaultRecoveryManager::new(budget(3, 5)).recover(&ctx.ctx(&failure), &failure),
            RecoveryAction::RetrySameNode {
                delay: Duration::from_secs(0),
                reuse_idempotency_key: true,
            }
        );
    }

    #[test]
    fn none_transient_without_retry_budget_terminates() {
        let ctx = ctx_for(EffectState::None, None, vec![]);
        let failure = FailureClass::ToolError(ExecutionError {
            kind: "net".into(),
            message: "timeout".into(),
            retriable: true,
        });
        assert!(matches!(
            DefaultRecoveryManager::new(budget(0, 5)).recover(&ctx.ctx(&failure), &failure),
            RecoveryAction::Terminate(_)
        ));
    }

    #[test]
    fn none_permanent_with_alternatives_resolves_alternative() {
        let alt = interpreter_protocol::traits::ResolvedTool {
            id: "alt.tool".into(),
            version: "1".into(),
            supports_status_query: false,
            supports_rollback: false,
            supports_commit_prepared: false,
            compensation_ref: None,
            sink_classes: vec![],
        };
        let ctx = ctx_for(EffectState::None, None, vec![alt]);
        let failure = FailureClass::ToolError(ExecutionError {
            kind: "perm".into(),
            message: "bad".into(),
            retriable: false,
        });
        assert_eq!(
            DefaultRecoveryManager::new(budget(5, 5)).recover(&ctx.ctx(&failure), &failure),
            RecoveryAction::ResolveAlternative
        );
    }

    #[test]
    fn none_permanent_no_alternatives_reretrieves_then_terminates() {
        let ctx = ctx_for(EffectState::None, None, vec![]);
        let failure = FailureClass::CapabilityMissing;
        // retrieval budget available → Reretrieve.
        assert_eq!(
            DefaultRecoveryManager::new(budget(5, 2)).recover(&ctx.ctx(&failure), &failure),
            RecoveryAction::Reretrieve
        );
        // no retrieval budget → Terminate.
        assert!(matches!(
            DefaultRecoveryManager::new(budget(5, 0)).recover(&ctx.ctx(&failure), &failure),
            RecoveryAction::Terminate(_)
        ));
    }

    #[test]
    fn none_schema_violation_retries_without_reusing_idempotency_key() {
        let ctx = ctx_for(EffectState::None, None, vec![]);
        let failure = FailureClass::SchemaViolation("bad json".into());
        assert_eq!(
            DefaultRecoveryManager::new(budget(2, 5)).recover(&ctx.ctx(&failure), &failure),
            RecoveryAction::RetrySameNode {
                delay: Duration::from_secs(0),
                reuse_idempotency_key: false,
            }
        );
    }

    #[test]
    fn none_postcondition_failed_reretrieves_with_budget_else_terminates() {
        let ctx = ctx_for(EffectState::None, None, vec![]);
        let failure = FailureClass::PostconditionFailed("/score".into());
        assert_eq!(
            DefaultRecoveryManager::new(budget(5, 1)).recover(&ctx.ctx(&failure), &failure),
            RecoveryAction::Reretrieve
        );
        assert!(matches!(
            DefaultRecoveryManager::new(budget(5, 0)).recover(&ctx.ctx(&failure), &failure),
            RecoveryAction::Terminate(_)
        ));
    }

    #[test]
    fn graph_invalid_terminates() {
        let ctx = ctx_for(EffectState::None, None, vec![]);
        let failure = FailureClass::GraphInvalid(
            interpreter_protocol::traits::GraphError::Cycle("c".into()),
        );
        assert!(matches!(
            DefaultRecoveryManager::new(budget(5, 5)).recover(&ctx.ctx(&failure), &failure),
            RecoveryAction::Terminate(_)
        ));
    }

    #[test]
    fn no_receipt_defaults_to_none_effect_state() {
        // With no receipt, effect_state defaults to None → branch on failure.
        let node = node();
        let failure = FailureClass::ToolError(ExecutionError {
            kind: "net".into(),
            message: "timeout".into(),
            retriable: true,
        });
        let ctx = RecoveryContext {
            node: &node,
            attempt: 0,
            failure: &failure,
            receipt: None,
            alternatives: &[],
            history: &[],
            graph_revision: 0,
            is_required_output: true,
            tool_recovery: None,
        };
        assert_eq!(
            DefaultRecoveryManager::new(budget(2, 2)).recover(&ctx, &failure),
            RecoveryAction::RetrySameNode {
                delay: Duration::from_secs(0),
                reuse_idempotency_key: true,
            }
        );
    }
}
