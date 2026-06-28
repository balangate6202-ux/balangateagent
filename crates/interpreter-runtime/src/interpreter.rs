//! `Spine` — the AgentInterpreter run-to-quiescence loop + resume (Task 7.2/7.3,
//! contract A14).
//!
//! `Spine` composes every Phase 0–6 piece (compiler, structure validator, the
//! `SqliteRunStore`, the `DefaultNodeExecutor`, the evaluator, the recovery
//! manager + `RecoveryRunner`, the approval authority, a `RuntimeFeatures`, and a
//! `LockTable`) into the protocol [`Interpreter`] trait: `start` / `resume` /
//! `cancel` / `status`.
//!
//! ## Single budget authority = the STORE (A8/A14)
//! The Spine holds NO in-memory budget. The ONLY Step decrement happens inside
//! `store.commit_invocation_start` (and recovery budget deltas inside
//! `commit_recovery_transition` / `commit_invocation_result`). The drive loop
//! never tracks a ledger; it reads `store.snapshot().budget` only to give the
//! recovery manager a read-only view, and to detect a seeded run.
//!
//! ## The drive loop (A14)
//! `drive` is shared by `start` and `resume`. Each iteration:
//!   1. Read `store.snapshot()`; if cancelled → `Cancelled`.
//!   2. Pick the first `Pending` node whose `InputSource::Node` deps are all
//!      `Done` (a REAL DAG read from the node's input bindings).
//!   3. Build a `PrepareRequest` with REAL data: `task_inputs` from the stored
//!      `TaskSpec`, `upstream` = a map of each completed dep's stored output
//!      `DataEnvelope`, `execution_generation` = the store-tracked generation.
//!   4. If the node is flagged approval-admitted, LOAD its persisted prepared
//!      (no re-prepare); else `executor.prepare(&req)`.
//!   5. Lock → revalidate (Err → release, bump generation, back to Pending) →
//!      `commit_invocation_start` (the ONLY Step decrement; `StepExhausted` →
//!      `Failed(StepExhausted)`) → `execute` → `evaluate` →
//!      `commit_invocation_result` (Pass persists the output envelope, node Done)
//!      / recovery transition.
//!   6. Loop until no node is runnable; then classify quiescence.
//!
//! ## Resume (A14)
//! `resume(run_id, ev)`:
//!   - If `ev` carries a signed `ApprovalReceipt`: load the persisted prepared's
//!     `ApprovalSubject`, `gate_admits` against the receipt; if admitted, mark the
//!     node approval-admitted (so drive runs its EXISTING persisted prepared,
//!     never re-prepares); if not, leave it suspended (re-request).
//!   - Re-dispatch any `PendingRecovery{Planned}` via `RecoveryRunner`.
//!   - Then `drive` (rebuild context purely from the snapshot — never recompile,
//!     never re-seed budget).

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use async_trait::async_trait;

use interpreter_protocol::approval::{ApprovalReceipt, HumanRequest};
use interpreter_protocol::budget::{BudgetDelta, BudgetLedger, Termination};
use interpreter_protocol::data::DataEnvelope;
use interpreter_protocol::graph::{
    ExecGraph, ExecNode, InputSource, NodeCriticality, NodeState,
};
use interpreter_protocol::invocation::{
    ExecutionReceipt, PrepareRequest, PrepareResult, PreparedInvocation,
};
use interpreter_protocol::program::SkillProgram;
use interpreter_protocol::recovery::{
    FailureClass, RecoveryAction, RecoveryContext, RecoveryDispatchState, RecoveryInvocation,
    RecoveryOperationKind, ResolvedToolRecovery, Verdict,
};
use interpreter_protocol::run::{
    CancelResult, ExternalEvent, QuiescentRunStatus, RunRequest, RunSnapshot, RuntimeFeatures,
};
use interpreter_protocol::trace::DecisionKind;
use interpreter_protocol::traits::{
    DispatchOutcome, Evaluator, GraphValidator, Interpreter, NodeExecutor, RecoveryManager,
    RunStore, SkillCompiler, StoreError, TaskSpec,
};

use crate::approval::{gate_admits, ApprovalAuthority};
use crate::compiler::DefaultSkillCompiler;
use crate::evaluator::DefaultEvaluator;
use crate::executor::{DefaultNodeExecutor, ModelHost, ToolHost};
use crate::locks::{LockError, LockTable};
use crate::recovery::{DefaultRecoveryManager, RecoveryRunner};
use crate::store::{LocalKeyProtector, SqliteRunStore};
use crate::validate::StructureValidator;

/// A no-op budget delta (used when a tx must not change the budget, e.g. a Pass).
fn zero_delta() -> BudgetDelta {
    BudgetDelta {
        step: 0,
        retrieval: 0,
        retry: 0,
        replan: 0,
    }
}

/// Maximum re-prepares per node per drive (bounds the revalidate-drift loop so a
/// node can never spin forever; an exhausted budget would also stop it via the
/// store, but this is a tighter, generation-based guard — A14).
const MAX_REPREPARES: u32 = 8;

/// The interpreter spine. Generic over the tool/model hosts (so the executor type
/// is concrete). The store protector is the local `LocalKeyProtector` (A9 seam).
pub struct Spine<T: ToolHost, M: ModelHost> {
    compiler: DefaultSkillCompiler,
    validator: StructureValidator,
    store: SqliteRunStore<LocalKeyProtector>,
    executor: DefaultNodeExecutor<T, M>,
    evaluator: DefaultEvaluator,
    /// Approval authority — verifies signed receipts in the resume approval gate.
    authority: ApprovalAuthority,
    features: RuntimeFeatures,
    locks: LockTable,
    /// Default budget seeded once per run at `start`.
    default_budget: BudgetLedger,
    /// Skill registry: `start` looks up the program by `RunRequest.skill_id`.
    programs: Mutex<HashMap<String, SkillProgram>>,
}

impl<T: ToolHost, M: ModelHost> Spine<T, M> {
    /// Compose the spine from its components.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        compiler: DefaultSkillCompiler,
        validator: StructureValidator,
        store: SqliteRunStore<LocalKeyProtector>,
        executor: DefaultNodeExecutor<T, M>,
        evaluator: DefaultEvaluator,
        authority: ApprovalAuthority,
        features: RuntimeFeatures,
        locks: LockTable,
        default_budget: BudgetLedger,
    ) -> Self {
        Self {
            compiler,
            validator,
            store,
            executor,
            evaluator,
            authority,
            features,
            locks,
            default_budget,
            programs: Mutex::new(HashMap::new()),
        }
    }

    /// Register a `SkillProgram` under its skill id (the `RunRequest.skill_id`
    /// key). `start` compiles the registered program with the request's task spec.
    pub fn register_program(&self, program: SkillProgram) {
        self.programs
            .lock()
            .expect("programs mutex poisoned")
            .insert(program.skill_id.clone(), program);
    }

    /// Borrow the store (tests inspect budget / trace / node states).
    pub fn store(&self) -> &SqliteRunStore<LocalKeyProtector> {
        &self.store
    }

    // -----------------------------------------------------------------------
    // The run-to-quiescence loop (A14)
    // -----------------------------------------------------------------------

    /// Drive the run to its next quiescent point. Seeded from `store.snapshot()`;
    /// shared by `start` and `resume` (idempotent restart never re-runs effects).
    async fn drive(&self, run_id: &str) -> QuiescentRunStatus {
        let graph = match self.store.read_graph(run_id) {
            Ok(graph) => graph,
            Err(err) => return Self::store_failure(err),
        };
        let task = match self.store.read_task_spec(run_id) {
            Ok(task) => task,
            Err(err) => return Self::store_failure(err),
        };

        // First, re-dispatch any Planned recoveries left by a previous crash/turn.
        if let Some(status) = self.redispatch_pending_recoveries(run_id).await {
            return status;
        }

        loop {
            let snapshot = match self.store.snapshot(run_id) {
                Ok(snapshot) => snapshot,
                Err(err) => return Self::store_failure(err),
            };
            if self.store.is_cancelled(run_id).unwrap_or(false) {
                return QuiescentRunStatus::Cancelled;
            }

            // Pick the first runnable Pending node (all Node-deps Done — real DAG).
            let Some(node) = pick_runnable(&graph, &snapshot) else {
                // No runnable node — classify quiescence.
                return self.quiescence(run_id, &graph, &snapshot);
            };

            match self.run_one_node(run_id, &graph, &task, &node).await {
                NodeStep::Advanced => continue,
                NodeStep::Terminal(status) => return status,
            }
        }
    }

    /// Process exactly ONE runnable node. Returns whether the loop should continue
    /// or the run terminated.
    async fn run_one_node(
        &self,
        run_id: &str,
        graph: &ExecGraph,
        task: &TaskSpec,
        node: &ExecNode,
    ) -> NodeStep {
        let node_id = node.id.as_str();

        // (Re-)prepare bounded by MAX_REPREPARES (revalidate drift / generation
        // bump). The store generation is the durable authority.
        let mut reprepares = 0u32;
        loop {
            // Build the PrepareRequest with REAL data (A14).
            let generation = self.store.read_generation(run_id, node_id).unwrap_or(0);
            let upstream = match self.collect_upstream(run_id, node) {
                Ok(map) => map,
                Err(err) => return NodeStep::Terminal(Self::store_failure(err)),
            };

            // A node flagged approval-admitted runs its EXISTING persisted prepared
            // (no re-prepare — same tool/args/grant), per A14 resume.
            let prepared = if self.store.is_node_approved(run_id, node_id).unwrap_or(false) {
                match self.store.load_prepared(run_id, node_id) {
                    Ok(Some(prepared)) => prepared,
                    Ok(None) => {
                        // Flag set but no persisted prepared — defensive: re-prepare.
                        self.store.clear_node_approved(run_id, node_id).ok();
                        continue;
                    }
                    Err(err) => return NodeStep::Terminal(Self::store_failure(err)),
                }
            } else {
                let req = PrepareRequest {
                    run_id: run_id.to_string(),
                    graph_revision: graph.revision,
                    node: node.clone(),
                    attempt: 0,
                    task_inputs: task.inputs.clone(),
                    upstream,
                    execution_generation: generation,
                    policy_epoch: 1,
                    authority_epoch: 1,
                };
                match self.executor.prepare(&req).await {
                    PrepareResult::Ready(prepared) => prepared,
                    PrepareResult::AwaitingApproval { approval_id, prepared } => {
                        // Commit a suspension: persist the prepared (+subject) + a
                        // HumanRequest::Approval, node → Suspended. Continue the loop.
                        if let Err(status) =
                            self.suspend_for_approval(run_id, node_id, &approval_id, &prepared)
                        {
                            return NodeStep::Terminal(status);
                        }
                        return NodeStep::Advanced;
                    }
                    other => {
                        // CapabilityMissing / Denied / Failed.
                        return self.handle_prepare_failure(run_id, node, &format!("{other:?}"));
                    }
                }
            };

            // Acquire locks (owner = prepared_hash) so release is guaranteed.
            let outcome = self
                .locks
                .with_claims(
                    &prepared.prepared_hash,
                    &prepared.resolved_resource_claims,
                    || async { self.run_locked(run_id, graph, node, &prepared).await },
                )
                .await;

            match outcome {
                Ok(LockedResult::Advanced) => return NodeStep::Advanced,
                Ok(LockedResult::Terminal(status)) => return NodeStep::Terminal(status),
                Ok(LockedResult::RePrepare) => {
                    reprepares += 1;
                    if reprepares >= MAX_REPREPARES {
                        // Bounded: treat persistent drift as a blocked node.
                        self.store.set_node_state(run_id, node_id, NodeState::Blocked).ok();
                        return NodeStep::Advanced;
                    }
                    continue;
                }
                Err(LockError::Conflict { .. }) => {
                    // Single-threaded v1 loop: a conflict shouldn't normally occur.
                    // Treat as Blocked (do NOT busy-spin).
                    self.store.set_node_state(run_id, node_id, NodeState::Blocked).ok();
                    return NodeStep::Advanced;
                }
            }
        }
    }

    /// The locked body: revalidate → WAL-start (the ONLY Step decrement) →
    /// execute → evaluate → result/recovery transition.
    async fn run_locked(
        &self,
        run_id: &str,
        graph: &ExecGraph,
        node: &ExecNode,
        prepared: &PreparedInvocation,
    ) -> LockedResult {
        let node_id = node.id.as_str();

        // Revalidate (TOCTOU). On drift: release (returning unwinds the lock), bump
        // generation, set node Pending, re-prepare next iteration.
        if self.executor.revalidate(prepared).await.is_err() {
            self.store.bump_generation(run_id, node_id).ok();
            self.store.set_node_state(run_id, node_id, NodeState::Pending).ok();
            return LockedResult::RePrepare;
        }

        // WAL-start: the ONLY Step decrement (A8). `?`/explicit — never `.ok()`.
        match self.store.commit_invocation_start(run_id, prepared) {
            Ok(()) => {}
            Err(StoreError::StepExhausted) => {
                return LockedResult::Terminal(QuiescentRunStatus::Failed(
                    Termination::StepExhausted,
                ));
            }
            Err(err) => return LockedResult::Terminal(Self::store_failure(err)),
        }

        // A node that was approval-admitted has now consumed its admission.
        self.store.clear_node_approved(run_id, node_id).ok();

        let receipt = self.executor.execute(prepared).await;
        let verdict = self.evaluator.evaluate(node, &receipt);

        match verdict {
            Verdict::Pass(_) => {
                // Persist the node's output envelope for downstream binding, then
                // commit the result (Done + Decision::Pass) in one tx.
                if let interpreter_protocol::invocation::NodeOutcome::Success(envelope) =
                    &receipt.outcome
                {
                    self.store
                        .store_output_envelope(run_id, node_id, envelope)
                        .ok();
                }
                if let Err(err) = self.store.commit_invocation_result(
                    run_id,
                    node_id,
                    &receipt,
                    DecisionKind::Pass,
                    NodeState::Done,
                    &zero_delta(),
                ) {
                    return LockedResult::Terminal(Self::store_failure(err));
                }
                LockedResult::Advanced
            }
            Verdict::NeedsRecovery(failure) => {
                self.handle_recovery(run_id, graph, node, &receipt, &failure).await
            }
            Verdict::Block => {
                if let Err(err) = self.store.commit_invocation_result(
                    run_id,
                    node_id,
                    &receipt,
                    DecisionKind::Block,
                    NodeState::Blocked,
                    &zero_delta(),
                ) {
                    return LockedResult::Terminal(Self::store_failure(err));
                }
                LockedResult::Advanced
            }
            Verdict::Terminate(t) => {
                // Record the finished receipt + Terminate decision; node Failed.
                self.store
                    .commit_invocation_result(
                        run_id,
                        node_id,
                        &receipt,
                        DecisionKind::Terminate,
                        NodeState::Failed,
                        &zero_delta(),
                    )
                    .ok();
                LockedResult::Terminal(QuiescentRunStatus::Failed(t))
            }
        }
    }

    /// Handle a `NeedsRecovery` verdict: decide the action, commit ONE atomic
    /// recovery transition (Planned), then act on it (A14).
    async fn handle_recovery(
        &self,
        run_id: &str,
        graph: &ExecGraph,
        node: &ExecNode,
        receipt: &ExecutionReceipt,
        failure: &FailureClass,
    ) -> LockedResult {
        let node_id = node.id.as_str();

        // Read-only budget snapshot drives the manager's retry-vs-terminate choice.
        let budget = self
            .store
            .snapshot(run_id)
            .map(|s| s.budget)
            .unwrap_or(BudgetLedger {
                step: 0,
                retrieval: 0,
                retry: 0,
                replan: 0,
            });
        let manager = DefaultRecoveryManager::new(budget);

        let tool_recovery = tool_recovery_for(node);
        let ctx = RecoveryContext {
            node,
            attempt: receipt.attempt,
            failure,
            receipt: Some(receipt),
            alternatives: &[],
            history: &[],
            graph_revision: graph.revision,
            is_required_output: node.criticality == NodeCriticality::Required,
            tool_recovery: tool_recovery.as_ref(),
        };
        let action = manager.recover(&ctx, failure);

        let recovery_id = format!("rec::{}::{}", node_id, receipt.attempt);
        let (new_state, human, delta) = self.recovery_plan(&action, node_id);

        // ONE atomic transition: budget delta + PendingRecovery(Planned) + node
        // state + optional human + Decision.
        if let Err(err) = self.store.commit_recovery_transition(
            run_id,
            node_id,
            &action,
            &delta,
            new_state,
            human.as_ref(),
            DecisionKind::NeedsRecovery,
            &recovery_id,
        ) {
            return LockedResult::Terminal(Self::store_failure(err));
        }

        // Act on the action.
        match &action {
            RecoveryAction::RetrySameNode { .. }
            | RecoveryAction::ResolveAlternative
            | RecoveryAction::Reretrieve => {
                // Re-run the node: bump generation for an alternative resolution.
                if matches!(action, RecoveryAction::ResolveAlternative) {
                    self.store.bump_generation(run_id, node_id).ok();
                }
                self.store.set_node_state(run_id, node_id, NodeState::Pending).ok();
                // Mark the recovery finished (its plan = "re-run the node"); the
                // node retry itself flows through the normal WAL path.
                self.store
                    .set_recovery_state(run_id, &recovery_id, RecoveryDispatchState::Finished)
                    .ok();
                LockedResult::Advanced
            }
            RecoveryAction::QueryInvocationStatus { .. }
            | RecoveryAction::CommitPrepared { .. }
            | RecoveryAction::RollbackPrepared { .. }
            | RecoveryAction::Compensate { .. } => {
                self.run_recovery_op(run_id, node, &action, &recovery_id).await
            }
            RecoveryAction::RequestHumanDecision { .. } => {
                // The transition already set Suspended + the human request.
                LockedResult::Advanced
            }
            RecoveryAction::Terminate(t) => LockedResult::Terminal(QuiescentRunStatus::Failed(
                t.clone(),
            )),
        }
    }

    /// Dispatch a pipeline-routed recovery op via `RecoveryRunner` (NOT a silent
    /// human downgrade): it leaves its OWN receipt (A13/A14).
    async fn run_recovery_op(
        &self,
        run_id: &str,
        node: &ExecNode,
        action: &RecoveryAction,
        recovery_id: &str,
    ) -> LockedResult {
        let Some(op) = recovery_invocation_for(node, action) else {
            // No routable op (shouldn't happen for these variants) — leave for human.
            return LockedResult::Advanced;
        };
        let runner = RecoveryRunner::new(&self.executor, &self.store);
        match runner.run(run_id, &op, recovery_id, &self.locks).await {
            Ok(DispatchOutcome::Ran(_receipt)) => {
                // The op ran; set the node Pending so the loop re-evaluates it
                // (its effect-state is now resolved).
                self.store.set_node_state(run_id, &node.id, NodeState::Pending).ok();
                LockedResult::Advanced
            }
            Ok(DispatchOutcome::Busy) => {
                // Leave for next iteration (Planned recovery remains).
                LockedResult::Advanced
            }
            Ok(DispatchOutcome::Suspended(human)) => {
                self.store
                    .set_node_state(run_id, &node.id, NodeState::Suspended)
                    .ok();
                // Persist the human request (so quiescence surfaces it).
                self.persist_human(run_id, &node.id, &human).ok();
                LockedResult::Advanced
            }
            Ok(DispatchOutcome::PrepareFailed(detail)) => {
                self.handle_prepare_failure(run_id, node, &detail)
                    .into_locked()
            }
            Err(_run_error) => {
                // Result-persistence-unknown / store error during the op: block the
                // node (do not silently complete; the op may have a real effect).
                self.store.set_node_state(run_id, &node.id, NodeState::Blocked).ok();
                LockedResult::Advanced
            }
        }
    }

    /// Re-dispatch any persisted `PendingRecovery{Planned}` (crash/turn boundary).
    /// Returns `Some(terminal)` only if a redispatch terminates the run.
    async fn redispatch_pending_recoveries(&self, run_id: &str) -> Option<QuiescentRunStatus> {
        let snapshot = self.store.snapshot(run_id).ok()?;
        let graph = self.store.read_graph(run_id).ok()?;
        for pending in &snapshot.pending_recoveries {
            if pending.state != RecoveryDispatchState::Planned {
                continue;
            }
            let Some(node) = graph.nodes.iter().find(|n| n.id == pending.parent_node_id) else {
                continue;
            };
            match &pending.action {
                RecoveryAction::QueryInvocationStatus { .. }
                | RecoveryAction::CommitPrepared { .. }
                | RecoveryAction::RollbackPrepared { .. }
                | RecoveryAction::Compensate { .. } => {
                    let _ = self
                        .run_recovery_op(run_id, node, &pending.action, &pending.recovery_id)
                        .await;
                }
                RecoveryAction::RetrySameNode { .. }
                | RecoveryAction::ResolveAlternative
                | RecoveryAction::Reretrieve => {
                    self.store.set_node_state(run_id, &node.id, NodeState::Pending).ok();
                    self.store
                        .set_recovery_state(
                            run_id,
                            &pending.recovery_id,
                            RecoveryDispatchState::Finished,
                        )
                        .ok();
                }
                _ => {}
            }
        }
        None
    }

    // -----------------------------------------------------------------------
    // Helpers: upstream binding, suspension, prepare-failure, quiescence
    // -----------------------------------------------------------------------

    /// Collect the `upstream` map for a node: each completed `InputSource::Node`
    /// dep → its persisted output `DataEnvelope` (loaded from the store). This is
    /// what makes DAG binding REAL — the binder derives the downstream value from
    /// the actual upstream output envelope.
    fn collect_upstream(
        &self,
        run_id: &str,
        node: &ExecNode,
    ) -> Result<BTreeMap<String, DataEnvelope>, StoreError> {
        let mut map = BTreeMap::new();
        for dep in node_dep_ids(node) {
            if let Some(envelope) = self.store.load_output_envelope(run_id, &dep)? {
                map.insert(dep, envelope);
            }
        }
        Ok(map)
    }

    /// Commit an approval suspension: persist the prepared (+subject) so resume
    /// can run it without re-prepare, persist a `HumanRequest::Approval`, node →
    /// Suspended. (Persist via `commit_invocation_start` would consume budget +
    /// flip to Running — instead we seal the prepared via `load_prepared`'s table
    /// using a dedicated store helper.)
    fn suspend_for_approval(
        &self,
        run_id: &str,
        node_id: &str,
        approval_id: &str,
        prepared: &PreparedInvocation,
    ) -> Result<(), QuiescentRunStatus> {
        // Seal + persist the prepared (so resume loads the EXACT prepared).
        if let Err(err) = self.store.persist_prepared(run_id, node_id, prepared) {
            return Err(Self::store_failure(err));
        }
        let subject_summary = approval_subject_summary(prepared);
        let human = HumanRequest::Approval {
            approval_id: approval_id.to_string(),
            subject_summary,
        };
        if let Err(err) = self.persist_human(run_id, node_id, &human) {
            return Err(Self::store_failure(err));
        }
        if let Err(err) = self.store.set_node_state(run_id, node_id, NodeState::Suspended) {
            return Err(Self::store_failure(err));
        }
        Ok(())
    }

    /// Persist a `HumanRequest` for a node (suspension surfacing).
    fn persist_human(
        &self,
        run_id: &str,
        node_id: &str,
        human: &HumanRequest,
    ) -> Result<(), StoreError> {
        self.store.persist_human_request(run_id, node_id, human)
    }

    /// Handle a non-approval prepare failure: a Required node terminates the run
    /// `Failed(Unrecoverable)`; an Optional node is Blocked (A14).
    fn handle_prepare_failure(
        &self,
        run_id: &str,
        node: &ExecNode,
        detail: &str,
    ) -> NodeStep {
        if node.criticality == NodeCriticality::Required {
            self.store
                .set_node_state(run_id, &node.id, NodeState::Failed)
                .ok();
            NodeStep::Terminal(QuiescentRunStatus::Failed(Termination::Unrecoverable(
                detail.to_string(),
            )))
        } else {
            self.store
                .set_node_state(run_id, &node.id, NodeState::Blocked)
                .ok();
            NodeStep::Advanced
        }
    }

    /// Classify the run at a quiescent point: all Required nodes Done → Completed;
    /// else any Suspended → WaitingForHuman (collect the requests); else
    /// PartiallyCompleted (A14).
    fn quiescence(
        &self,
        run_id: &str,
        graph: &ExecGraph,
        snapshot: &RunSnapshot,
    ) -> QuiescentRunStatus {
        let all_required_done = graph
            .nodes
            .iter()
            .filter(|n| n.criticality == NodeCriticality::Required)
            .all(|n| snapshot.node_states.get(&n.id) == Some(&NodeState::Done));
        if all_required_done {
            return QuiescentRunStatus::Completed;
        }
        let any_suspended = snapshot
            .node_states
            .values()
            .any(|s| *s == NodeState::Suspended);
        if any_suspended {
            let requests = self.store.read_human_requests(run_id).unwrap_or_default();
            return QuiescentRunStatus::WaitingForHuman { requests };
        }
        QuiescentRunStatus::PartiallyCompleted
    }

    /// Compute (new node state, optional human request, budget delta) for an action
    /// committed via `commit_recovery_transition`.
    fn recovery_plan(
        &self,
        action: &RecoveryAction,
        _node_id: &str,
    ) -> (NodeState, Option<HumanRequest>, BudgetDelta) {
        match action {
            RecoveryAction::RetrySameNode { .. } => (
                NodeState::Pending,
                None,
                BudgetDelta {
                    step: 0,
                    retrieval: 0,
                    retry: 1,
                    replan: 0,
                },
            ),
            RecoveryAction::ResolveAlternative | RecoveryAction::Reretrieve => (
                NodeState::Pending,
                None,
                BudgetDelta {
                    step: 0,
                    retrieval: 1,
                    retry: 0,
                    replan: 0,
                },
            ),
            RecoveryAction::QueryInvocationStatus { .. }
            | RecoveryAction::CommitPrepared { .. }
            | RecoveryAction::RollbackPrepared { .. }
            | RecoveryAction::Compensate { .. } => {
                // The op itself walks the WAL (its own start/result); the planned
                // transition just records intent — no budget delta here.
                (NodeState::Running, None, zero_delta())
            }
            RecoveryAction::RequestHumanDecision { reason } => (
                NodeState::Suspended,
                Some(HumanRequest::Decision {
                    invocation_id: _node_id.to_string(),
                    reason: reason.clone(),
                }),
                zero_delta(),
            ),
            RecoveryAction::Terminate(_) => (NodeState::Failed, None, zero_delta()),
        }
    }

    /// Map a store error onto a terminal `Failed(Unrecoverable)` (no panics on the
    /// drive path — A14).
    fn store_failure(err: StoreError) -> QuiescentRunStatus {
        QuiescentRunStatus::Failed(Termination::Unrecoverable(format!("store: {err:?}")))
    }
}

// ---------------------------------------------------------------------------
// Interpreter trait impl
// ---------------------------------------------------------------------------

#[async_trait]
impl<T: ToolHost + Send + Sync, M: ModelHost + Send + Sync> Interpreter for Spine<T, M> {
    async fn start(&self, req: RunRequest) -> QuiescentRunStatus {
        // Idempotent restart: an existing run is NEVER re-seeded / re-compiled —
        // it just resumes (drive) so side effects never double-run (A14).
        match self.store.run_exists(&req.run_id) {
            Ok(true) => return self.drive(&req.run_id).await,
            Ok(false) => {}
            Err(err) => return Self::store_failure(err),
        }

        // Look up the registered program.
        let program = {
            let programs = self.programs.lock().expect("programs mutex poisoned");
            match programs.get(&req.skill_id) {
                Some(program) => program.clone(),
                None => {
                    return QuiescentRunStatus::Failed(Termination::Unrecoverable(format!(
                        "unknown skill: {}",
                        req.skill_id
                    )))
                }
            }
        };

        let task = TaskSpec {
            task_id: req.run_id.clone(),
            inputs: req.task_spec.clone(),
        };

        // Compile + structure-validate (rejects SubAgent via RuntimeFeatures).
        let graph = match self.compiler.compile(&program, &task) {
            Ok(graph) => graph,
            Err(err) => {
                return QuiescentRunStatus::Failed(Termination::Unrecoverable(format!(
                    "compile: {err:?}"
                )))
            }
        };
        if let Err(err) = self.validator.validate_structure(&graph, &self.features) {
            return QuiescentRunStatus::Failed(Termination::Unrecoverable(format!(
                "validate: {err:?}"
            )));
        }

        // Seed ONCE (graph + sealed task spec + budget + initial Pending states).
        if let Err(err) = self.store.seed_run(&req.run_id, &graph, &task, self.default_budget) {
            return Self::store_failure(err);
        }

        self.drive(&req.run_id).await
    }

    async fn resume(&self, run_id: &str, ev: ExternalEvent) -> QuiescentRunStatus {
        if self.store.is_cancelled(run_id).unwrap_or(false) {
            return QuiescentRunStatus::Cancelled;
        }
        // Never recompile / re-seed: rebuild context purely from the snapshot.
        if !self.store.run_exists(run_id).unwrap_or(false) {
            return QuiescentRunStatus::Failed(Termination::Unrecoverable(format!(
                "no such run: {run_id}"
            )));
        }

        // Approval receipt path: verify + gate_admits against the persisted subject,
        // then mark the node runnable to execute its EXISTING persisted prepared
        // (no re-prepare). A mismatched/expired receipt leaves the node suspended.
        if let Some(receipt) = &ev.approval {
            self.apply_approval_receipt(run_id, receipt);
        }

        self.drive(run_id).await
    }

    async fn cancel(&self, run_id: &str) -> CancelResult {
        match self.store.run_exists(run_id) {
            Ok(false) => return CancelResult::NotFound,
            Ok(true) => {}
            Err(_) => return CancelResult::NotFound,
        }
        match self.store.mark_cancelled(run_id) {
            Ok(true) => CancelResult::Cancelled,
            Ok(false) => CancelResult::AlreadyTerminal,
            Err(_) => CancelResult::NotFound,
        }
    }

    async fn status(&self, run_id: &str) -> RunSnapshot {
        // Read-only: no advancement.
        self.store.snapshot(run_id).unwrap_or(RunSnapshot {
            run_id: run_id.to_string(),
            graph_revision: 0,
            node_states: BTreeMap::new(),
            budget: BudgetLedger {
                step: 0,
                retrieval: 0,
                retry: 0,
                replan: 0,
            },
            suspensions: vec![],
            pending_recoveries: vec![],
        })
    }
}

impl<T: ToolHost, M: ModelHost> Spine<T, M> {
    /// Verify + gate an approval receipt; on admit, flag the node so drive runs its
    /// EXISTING persisted prepared (no re-prepare — same tool/args/grant). On
    /// reject (bad signature / tampered subject / wrong decision / expired), leave
    /// the node Suspended so drive re-surfaces the existing approval request.
    fn apply_approval_receipt(&self, run_id: &str, receipt: &ApprovalReceipt) {
        let node_id = receipt.subject.node_id.clone();
        // Load the persisted prepared for this node — its `approval_subject` is the
        // authoritative subject the user signed over (persisted at suspend time).
        let Ok(Some(prepared)) = self.store.load_prepared(run_id, &node_id) else {
            return;
        };
        let Some(persisted_subject) = prepared.approval_subject.clone() else {
            return;
        };
        if gate_admits(&self.authority, receipt, &persisted_subject) {
            // Admitted: mark runnable; drive loads + runs the persisted prepared.
            self.store.mark_node_approved(run_id, &node_id).ok();
        }
        // Not admitted → node stays Suspended (re-request).
    }
}

// ---------------------------------------------------------------------------
// Free helpers (DAG, recovery routing)
// ---------------------------------------------------------------------------

/// The `InputSource::Node` dependency ids of a node (the real DAG edges).
fn node_dep_ids(node: &ExecNode) -> Vec<String> {
    node.inputs
        .iter()
        .filter_map(|binding| match &binding.source {
            InputSource::Node { node_id, .. } => Some(node_id.clone()),
            _ => None,
        })
        .collect()
}

/// Pick the first `Pending` node whose every `InputSource::Node` dep is `Done`.
fn pick_runnable(graph: &ExecGraph, snapshot: &RunSnapshot) -> Option<ExecNode> {
    for node in &graph.nodes {
        if snapshot.node_states.get(&node.id) != Some(&NodeState::Pending) {
            continue;
        }
        let deps_done = node_dep_ids(node).iter().all(|dep| {
            snapshot.node_states.get(dep) == Some(&NodeState::Done)
        });
        if deps_done {
            return Some(node.clone());
        }
    }
    None
}

/// Derive a `ResolvedToolRecovery` from the node (v1: a recovery-capable tool;
/// the catalog's metadata is not threaded into the spine, so we infer from the
/// node's declared side-effect — a Reversible/Irreversible node is assumed
/// status-queryable so `Unknown` routes to QueryInvocationStatus, exercising the
/// RecoveryRunner path rather than a silent human downgrade).
fn tool_recovery_for(node: &ExecNode) -> Option<ResolvedToolRecovery> {
    use interpreter_protocol::graph::SideEffectClass;
    match node.side_effect {
        SideEffectClass::Pure | SideEffectClass::ReadOnly => None,
        SideEffectClass::Reversible | SideEffectClass::Irreversible => Some(ResolvedToolRecovery {
            supports_status_query: true,
            supports_rollback: false,
            supports_commit_prepared: false,
            compensation_ref: None,
        }),
    }
}

/// Build a `RecoveryInvocation` for a pipeline-routed action.
fn recovery_invocation_for(node: &ExecNode, action: &RecoveryAction) -> Option<RecoveryInvocation> {
    let (kind, invocation_id) = match action {
        RecoveryAction::QueryInvocationStatus { invocation_id } => {
            (RecoveryOperationKind::QueryStatus, invocation_id.clone())
        }
        RecoveryAction::CommitPrepared { invocation_id } => {
            (RecoveryOperationKind::CommitPrepared, invocation_id.clone())
        }
        RecoveryAction::RollbackPrepared { invocation_id } => {
            (RecoveryOperationKind::RollbackPrepared, invocation_id.clone())
        }
        RecoveryAction::Compensate { invocation_id, .. } => {
            (RecoveryOperationKind::Compensate, invocation_id.clone())
        }
        _ => return None,
    };
    Some(RecoveryInvocation {
        parent_invocation_id: invocation_id,
        kind,
        // Reuse the node's capability as the recovery capability (v1: the same tool
        // exposes the recovery op). A real catalog would map to a dedicated cap.
        capability_ref: node
            .capability_ref
            .clone()
            .unwrap_or_else(|| node.id.clone()),
    })
}

/// Build a redacted `ApprovalSubjectSummary` for surfacing (no raw args).
fn approval_subject_summary(
    prepared: &PreparedInvocation,
) -> interpreter_protocol::approval::ApprovalSubjectSummary {
    let subject = prepared.approval_subject.clone();
    interpreter_protocol::approval::ApprovalSubjectSummary {
        run_id: prepared.identity.run_id.clone(),
        node_id: prepared.identity.node_id.clone(),
        executor_fingerprint: subject
            .as_ref()
            .map(|s| s.executor_fingerprint.clone())
            .unwrap_or_default(),
        normalized_args_hash: prepared.normalized_args_hash.clone(),
        expires_at: prepared.expires_at,
    }
}

// ---------------------------------------------------------------------------
// Internal control-flow enums
// ---------------------------------------------------------------------------

/// Result of processing one node in the drive loop.
enum NodeStep {
    /// Made progress (or recorded a suspension/block) — continue the loop.
    Advanced,
    /// The run reached a terminal status.
    Terminal(QuiescentRunStatus),
}

impl NodeStep {
    /// Reinterpret a `NodeStep` as a `LockedResult` (used when a recovery-op
    /// prepare-failure must propagate criticality handling from inside the lock).
    fn into_locked(self) -> LockedResult {
        match self {
            NodeStep::Advanced => LockedResult::Advanced,
            NodeStep::Terminal(status) => LockedResult::Terminal(status),
        }
    }
}

/// Result of the locked body of `run_one_node`.
enum LockedResult {
    Advanced,
    Terminal(QuiescentRunStatus),
    /// Revalidate drift: release, bump generation, re-prepare next iteration.
    RePrepare,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    use interpreter_protocol::approval::ApprovalDecision;
    use interpreter_protocol::graph::NodeKind;
    use interpreter_protocol::trace::TraceEvent;

    use crate::store::SqliteRunStore;
    use crate::test_support::{
        all_allow_parties, budget, cleanup, det_node_from_node, det_node_from_task, fixed_now,
        in_memory_store, irreversible_node, permissive_ctx, program, temp_db_path, test_authority,
        trusted_provenance, FlakyToolHost, StubCatalog, StubSecretMaterializer, StubSecretResolver,
        TestModelHost, TestToolHost,
    };
    use crate::compiler::DefaultSkillCompiler;
    use crate::evaluator::DefaultEvaluator;
    use crate::executor::DefaultNodeExecutor;
    use crate::locks::LockTable;
    use crate::store::LocalKeyProtector;
    use crate::validate::StructureValidator;

    /// v1 RuntimeFeatures: {Deterministic, Semantic} (SubAgent rejected).
    fn features() -> RuntimeFeatures {
        let mut kinds = BTreeSet::new();
        kinds.insert(NodeKind::Deterministic);
        kinds.insert(NodeKind::Semantic);
        RuntimeFeatures {
            supported_node_kinds: kinds,
        }
    }

    /// Build a Spine over the given store + tool host with `step` Step budget.
    fn spine_with(
        store: SqliteRunStore<LocalKeyProtector>,
        tools: TestToolHost,
        step: u32,
    ) -> Spine<TestToolHost, TestModelHost> {
        let executor = DefaultNodeExecutor::new(
            tools,
            TestModelHost::default(),
            trusted_provenance(),
            Box::new(StubSecretResolver),
            Box::new(StubSecretMaterializer),
            Box::new(StubCatalog),
            all_allow_parties(),
            permissive_ctx(),
            fixed_now,
        );
        Spine::new(
            DefaultSkillCompiler::default(),
            StructureValidator,
            store,
            executor,
            DefaultEvaluator::new(),
            test_authority(),
            features(),
            LockTable::new(),
            budget(step),
        )
    }

    fn run_request(run_id: &str, skill_id: &str, inputs: serde_json::Value) -> RunRequest {
        RunRequest {
            run_id: run_id.into(),
            skill_id: skill_id.into(),
            task_spec: inputs,
        }
    }

    // -------------------------------------------------------------------
    // Happy path: 2-node DAG, B consumes A's output value (real binding).
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn happy_path_two_node_dag_binds_upstream_value() {
        let store = in_memory_store();
        let tools = TestToolHost::new();
        let count = tools.invoke_count.clone();
        let spine = spine_with(store, tools, 10);
        // A reads /symbol; B reads A's output at /node (= "a").
        let prog = program(
            "skill.dag",
            vec![
                det_node_from_task("a", "/symbol", "symbol"),
                det_node_from_node("b", "a", "/node", "upstream_param"),
            ],
        );
        spine.register_program(prog);

        let status = spine
            .start(run_request("run-dag", "skill.dag", serde_json::json!({"symbol": "X"})))
            .await;
        assert_eq!(status, QuiescentRunStatus::Completed);
        // Both nodes ran exactly once.
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);

        // (a) DAG binding: B's persisted output echoes the value it bound from A.
        // B's args = {"upstream_param": "a"} (A's output /node), so B's output
        // {"echo": {"upstream_param":"a"}, "node":"b"}.
        let b_out = spine
            .store()
            .load_output_envelope("run-dag", "b")
            .unwrap()
            .expect("b output");
        let bound = b_out.value.pointer("/echo/upstream_param").unwrap();
        assert_eq!(bound, &serde_json::json!("a"));
    }

    // -------------------------------------------------------------------
    // Step budget = 0 → Failed(StepExhausted).
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn step_budget_zero_fails_step_exhausted() {
        let store = in_memory_store();
        let spine = spine_with(store, TestToolHost::new(), 0);
        let prog = program("skill.one", vec![det_node_from_task("a", "/symbol", "symbol")]);
        spine.register_program(prog);
        let status = spine
            .start(run_request("run-0", "skill.one", serde_json::json!({"symbol": "X"})))
            .await;
        assert_eq!(status, QuiescentRunStatus::Failed(Termination::StepExhausted));
    }

    // -------------------------------------------------------------------
    // Restart idempotency: second start does NOT double-run side effects.
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn restart_with_same_run_id_does_not_rerun_side_effects() {
        let store = in_memory_store();
        let tools = TestToolHost::new();
        let count = tools.invoke_count.clone();
        let spine = spine_with(store, tools, 10);
        let prog = program("skill.one", vec![det_node_from_task("a", "/symbol", "symbol")]);
        spine.register_program(prog);
        let req = run_request("run-idem", "skill.one", serde_json::json!({"symbol": "X"}));

        let s1 = spine.start(req.clone()).await;
        assert_eq!(s1, QuiescentRunStatus::Completed);
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Second start with the SAME run_id: idempotent restart (drive only) — the
        // node is already Done, so invoke must NOT run again.
        let s2 = spine.start(req).await;
        assert_eq!(s2, QuiescentRunStatus::Completed);
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    // -------------------------------------------------------------------
    // Approval suspend → resume runs the PERSISTED prepared (no re-prepare),
    // and a mismatched receipt is rejected.
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn approval_suspend_then_resume_runs_persisted_prepared() {
        let store = in_memory_store();
        let tools = TestToolHost::new();
        let count = tools.invoke_count.clone();
        let spine = spine_with(store, tools, 10);
        // An Irreversible node floors to RequireApproval (all-Allow parties).
        let prog = program("skill.appr", vec![irreversible_node("a")]);
        spine.register_program(prog);

        let status = spine
            .start(run_request("run-ap", "skill.appr", serde_json::json!({"symbol": "X"})))
            .await;
        // Suspended for approval — no side effect yet.
        let requests = match status {
            QuiescentRunStatus::WaitingForHuman { requests } => requests,
            other => panic!("expected WaitingForHuman, got {other:?}"),
        };
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 0);
        let approval_id = match &requests[0] {
            HumanRequest::Approval { approval_id, .. } => approval_id.clone(),
            other => panic!("expected Approval, got {other:?}"),
        };
        assert!(!approval_id.is_empty());

        // Load the persisted prepared's subject (the exact thing the user signs).
        let prepared = spine.store().load_prepared("run-ap", "a").unwrap().unwrap();
        let subject = prepared.approval_subject.clone().unwrap();

        // --- mismatched receipt: tamper the args hash → NOT admitted ---
        let mut bad_subject = subject.clone();
        bad_subject.normalized_args_hash = "TAMPERED".into();
        let bad_receipt = test_authority()
            .sign(bad_subject, ApprovalDecision::Approved, "mallory")
            .unwrap();
        let still_waiting = spine
            .resume(
                "run-ap",
                ExternalEvent {
                    approval: Some(bad_receipt),
                    human_decision: None,
                },
            )
            .await;
        assert!(matches!(
            still_waiting,
            QuiescentRunStatus::WaitingForHuman { .. }
        ));
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 0);

        // --- correct receipt over the EXACT persisted subject → admitted ---
        let good_receipt = test_authority()
            .sign(subject, ApprovalDecision::Approved, "alice")
            .unwrap();
        let done = spine
            .resume(
                "run-ap",
                ExternalEvent {
                    approval: Some(good_receipt),
                    human_decision: None,
                },
            )
            .await;
        assert_eq!(done, QuiescentRunStatus::Completed);
        // The persisted prepared executed exactly once (no re-prepare double-run).
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    // -------------------------------------------------------------------
    // Recovery: RetrySameNode path advances (flaky tool succeeds on retry).
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn needs_recovery_retry_same_node_advances() {
        // Build a Spine over a FlakyToolHost via a manual executor.
        let store = in_memory_store();
        let tools = FlakyToolHost::default();
        let count = tools.invoke_count.clone();
        let executor = DefaultNodeExecutor::new(
            tools,
            TestModelHost::default(),
            trusted_provenance(),
            Box::new(StubSecretResolver),
            Box::new(StubSecretMaterializer),
            Box::new(StubCatalog),
            all_allow_parties(),
            permissive_ctx(),
            fixed_now,
        );
        let spine = Spine::new(
            DefaultSkillCompiler::default(),
            StructureValidator,
            store,
            executor,
            DefaultEvaluator::new(),
            test_authority(),
            features(),
            LockTable::new(),
            budget(10),
        );
        let prog = program("skill.flaky", vec![det_node_from_task("a", "/symbol", "symbol")]);
        spine.register_program(prog);

        let status = spine
            .start(run_request("run-flaky", "skill.flaky", serde_json::json!({"symbol": "X"})))
            .await;
        assert_eq!(status, QuiescentRunStatus::Completed);
        // First invoke errored (retriable, effect None) → RetrySameNode → second
        // invoke succeeded: two invokes total.
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    // -------------------------------------------------------------------
    // Recovery op dispatched via RecoveryRunner leaves its OWN receipt.
    // (Unknown effect on a Reversible node → QueryInvocationStatus → runner.)
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn recovery_op_dispatched_via_runner_leaves_own_receipt() {
        use crate::test_support::UnknownEffectToolHost;
        let store = in_memory_store();
        // A Reversible node whose tool returns Unknown effect-state + a failing
        // postcondition → recovery manager routes to QueryInvocationStatus
        // (status-queryable tool) → RecoveryRunner dispatches it through the FULL
        // pipeline, leaving its OWN InvocationFinished receipt (NOT a silent human
        // downgrade). A small Step budget bounds the re-evaluation loop.
        let executor = DefaultNodeExecutor::new(
            UnknownEffectToolHost::default(),
            TestModelHost::default(),
            trusted_provenance(),
            Box::new(StubSecretResolver),
            Box::new(StubSecretMaterializer),
            Box::new(StubCatalog),
            all_allow_parties(),
            permissive_ctx(),
            fixed_now,
        );
        let spine = Spine::new(
            DefaultSkillCompiler::default(),
            StructureValidator,
            store,
            executor,
            DefaultEvaluator::new(),
            test_authority(),
            features(),
            LockTable::new(),
            budget(3),
        );
        let mut step = det_node_from_task("a", "/symbol", "symbol");
        step.side_effect = interpreter_protocol::graph::SideEffectClass::Reversible;
        // Trusted Constant input (not a tainted Task input) so the Reversible node
        // is NOT gated for approval — the path under test is the Unknown-effect
        // recovery routing, not the taint gate.
        step.inputs = vec![interpreter_protocol::graph::InputBinding {
            source: interpreter_protocol::graph::InputSource::Constant {
                value: serde_json::json!("X"),
            },
            as_param: "symbol".into(),
            required: true,
            default: None,
        }];
        step.postconditions = vec![interpreter_protocol::graph::ConditionSpec {
            kind: interpreter_protocol::graph::ConditionKind::Exists,
            json_pointer: "/never_present".into(),
            value: serde_json::json!(null),
        }];
        let prog = program("skill.rec", vec![step]);
        spine.register_program(prog);

        let _status = spine
            .start(run_request("run-rec", "skill.rec", serde_json::json!({"symbol": "X"})))
            .await;

        // A recovery op ran through the FULL pipeline (prepare→WAL-start→execute→
        // WAL-result) and left its OWN `InvocationFinished` receipt — NOT a silent
        // human downgrade. The node's NeedsRecovery path writes no Finished for the
        // node itself, so any `InvocationFinished` is a recovery op's own receipt.
        let finished = spine.store().count_trace("run-rec", |ev| {
            matches!(ev, TraceEvent::InvocationFinished(_))
        });
        assert!(
            finished >= 1,
            "expected the recovery op to leave its own receipt, got {finished} finished events"
        );
        // And a PendingRecovery transition was recorded (Planned), then dispatched.
        let snapshot = spine.store().snapshot("run-rec").unwrap();
        assert!(
            !snapshot.pending_recoveries.is_empty(),
            "expected a persisted recovery transition"
        );
    }

    // -------------------------------------------------------------------
    // cancel / status.
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn cancel_marks_run_and_status_is_read_only() {
        let store = in_memory_store();
        let tools = TestToolHost::new();
        let count = tools.invoke_count.clone();
        let spine = spine_with(store, tools, 10);
        let prog = program("skill.one", vec![det_node_from_task("a", "/symbol", "symbol")]);
        spine.register_program(prog);
        spine
            .start(run_request("run-c", "skill.one", serde_json::json!({"symbol": "X"})))
            .await;
        let before = count.load(std::sync::atomic::Ordering::SeqCst);

        assert_eq!(spine.cancel("run-c").await, CancelResult::Cancelled);
        assert_eq!(spine.cancel("run-c").await, CancelResult::AlreadyTerminal);
        assert_eq!(spine.cancel("nope").await, CancelResult::NotFound);

        // status is read-only — no advancement / no extra invoke.
        let snap = spine.status("run-c").await;
        assert_eq!(snap.run_id, "run-c");
        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), before);
    }

    // -------------------------------------------------------------------
    // Crash-then-resume: drive partway (approval suspend), drop the Spine,
    // reopen the file-backed store, resume → continues from the snapshot.
    // -------------------------------------------------------------------

    #[tokio::test]
    async fn crash_then_resume_continues_from_snapshot() {
        let path = temp_db_path("crash");
        let path_str = path.to_string_lossy().to_string();

        // Phase 1: start → suspend for approval, then DROP the spine (and store).
        let subject;
        {
            let store = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
            let spine = spine_with(store, TestToolHost::new(), 10);
            spine.register_program(program("skill.appr", vec![irreversible_node("a")]));
            let status = spine
                .start(run_request("run-x", "skill.appr", serde_json::json!({"symbol": "X"})))
                .await;
            assert!(matches!(status, QuiescentRunStatus::WaitingForHuman { .. }));
            subject = spine
                .store()
                .load_prepared("run-x", "a")
                .unwrap()
                .unwrap()
                .approval_subject
                .unwrap();
        } // spine + store dropped here (the "crash").

        // Phase 2: REOPEN the store, build a FRESH spine, resume with a good receipt.
        {
            let store = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
            let tools = TestToolHost::new();
            let count = tools.invoke_count.clone();
            let spine = spine_with(store, tools, 10);
            // resume never recompiles → the fresh spine does NOT need the program;
            // context is rebuilt purely from the persisted snapshot + prepared.
            let receipt = test_authority()
                .sign(subject, ApprovalDecision::Approved, "alice")
                .unwrap();
            let done = spine
                .resume(
                    "run-x",
                    ExternalEvent {
                        approval: Some(receipt),
                        human_decision: None,
                    },
                )
                .await;
            assert_eq!(done, QuiescentRunStatus::Completed);
            assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
        cleanup(&path);
    }
}
