//! §7 fault-injection matrix — the SP-A release gate, in ONE auditable place.
//!
//! Each `#[test]`/`#[tokio::test]` here maps to a row of the spec §7 matrix
//! (`docs/superpowers/specs/2026-06-27-agent-interpreter-spine-design.md`) and
//! the plan's "## 7 P0 acceptance tests" (plan v3 §A). The honest coverage map
//! lives in `docs/superpowers/SP-A-coverage.md`.
//!
//! Discipline (do not relax): every test asserts a REAL outcome — a
//! [`QuiescentRunStatus`], a [`RunStore::recover_effect_state`] / store invariant,
//! a [`gate_admits`] verdict, a [`GraphError`], a [`RecoveryAction`], or a
//! trace/invoke-count invariant — never merely that a type exists. The doubles
//! are REUSED from `interpreter_runtime::test_support` (exposed via the `testing`
//! feature); only a `SqlSinkCatalog` double is defined locally, because
//! `test_support::StubCatalog` is deliberately sink-clean.
//!
//! DEFERRED rows (SubAgent execution, TraceReplay/ReExecution) are NOT faked: the
//! SubAgent row asserts the v1 reject-at-validation behavior; the rest are
//! documented in the coverage map.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};

use interpreter_protocol::approval::{
    ApprovalDecision, ApprovalSubject, HumanRequest, SinkClass,
};
use interpreter_protocol::budget::Termination;
use interpreter_protocol::graph::{
    ConditionKind, ConditionSpec, ExecGraph, ExecNode, InputBinding, InputSource, NodeKind,
    SideEffectClass,
};
use interpreter_protocol::invocation::{EffectState, PrepareRequest, PrepareResult};
use interpreter_protocol::recovery::{
    FailureClass, RecoveryAction, RecoveryContext, RecoveryInvocation, RecoveryOperationKind,
    ResolvedToolRecovery,
};
use interpreter_protocol::run::{ExternalEvent, QuiescentRunStatus, RunRequest, RuntimeFeatures};
use interpreter_protocol::trace::{DecisionKind, TraceEvent};
use interpreter_protocol::traits::{
    GraphError, GraphValidator, Interpreter, NodeExecutor, RecoveryManager, ResolvedModel,
    ResolvedTool, RunStore, SkillCompiler, TaskSpec,
};

use interpreter_runtime::approval::{executor_fingerprint, gate_admits, ApprovalAuthority};
use interpreter_runtime::compiler::DefaultSkillCompiler;
use interpreter_runtime::evaluator::DefaultEvaluator;
use interpreter_runtime::executor::DefaultNodeExecutor;
use interpreter_runtime::interpreter::Spine;
use interpreter_runtime::locks::LockTable;
use interpreter_runtime::recovery::{DefaultRecoveryManager, RecoveryRunner};
use interpreter_runtime::resolver::ExecutorCatalog;
use interpreter_runtime::store::{LocalKeyProtector, SqliteRunStore};
use interpreter_runtime::validate::StructureValidator;

use interpreter_runtime::test_support::{
    all_allow_parties, budget, build_executor, cleanup, det_node_from_node, det_node_from_task,
    fixed_now, in_memory_store, irreversible_node, permissive_ctx, program, temp_db_path,
    test_authority, trusted_provenance, StubCatalog, StubSecretMaterializer, StubSecretResolver,
    TestModelHost, TestToolHost, UnknownEffectToolHost,
};

// ---------------------------------------------------------------------------
// Local helpers (reuse test_support doubles; only add what the gate needs).
// ---------------------------------------------------------------------------

/// v1 RuntimeFeatures: {Deterministic, Semantic} (SubAgent rejected).
fn features_v1() -> RuntimeFeatures {
    let mut kinds = BTreeSet::new();
    kinds.insert(NodeKind::Deterministic);
    kinds.insert(NodeKind::Semantic);
    RuntimeFeatures {
        supported_node_kinds: kinds,
    }
}

fn run_request(run_id: &str, skill_id: &str, inputs: serde_json::Value) -> RunRequest {
    RunRequest {
        run_id: run_id.into(),
        skill_id: skill_id.into(),
        task_spec: inputs,
    }
}

/// Build a `Spine` over `store` + `tools` with `step` Step budget, reusing the
/// test_support executor wiring. Mirrors `interpreter.rs::spine_with`.
fn spine_with(
    store: SqliteRunStore<LocalKeyProtector>,
    tools: TestToolHost,
    step: u32,
) -> Spine<TestToolHost, TestModelHost> {
    let executor = build_executor(tools, TestModelHost::default());
    Spine::new(
        DefaultSkillCompiler::default(),
        StructureValidator,
        store,
        executor,
        DefaultEvaluator::new(),
        test_authority(),
        features_v1(),
        LockTable::new(),
        budget(step),
    )
}

/// Compile a single-step program to recover the real `ExecNode`.
fn exec_node(step: interpreter_protocol::program::SkillStep) -> ExecNode {
    let prog = program("skill.one", vec![step]);
    let task = TaskSpec {
        task_id: "t".into(),
        inputs: serde_json::json!({}),
    };
    let graph = DefaultSkillCompiler::default().compile(&prog, &task).unwrap();
    graph.nodes.into_iter().next().unwrap()
}

fn one_node_graph(node: ExecNode) -> ExecGraph {
    ExecGraph {
        graph_id: "g".into(),
        revision: 1,
        protocol_version: "1".into(),
        compiler_version: "1".into(),
        task_spec_hash: "h".into(),
        skill_id: "s".into(),
        skill_checksum: "c".into(),
        nodes: vec![node],
    }
}

fn prepare_request(node: ExecNode, task_inputs: serde_json::Value) -> PrepareRequest {
    PrepareRequest {
        run_id: "run-1".into(),
        graph_revision: 1,
        node,
        attempt: 0,
        task_inputs,
        upstream: BTreeMap::new(),
        execution_generation: 0,
        policy_epoch: 1,
        authority_epoch: 1,
    }
}

/// A trusted-Constant Irreversible write node (NOT approval-gated) — prepares to a
/// `Ready` blob carrying a recognizable secret in its args.
const SECRET_ARG: &str = "ACCOUNT-1234-SECRET";

async fn prepared_write_node() -> interpreter_protocol::invocation::PreparedInvocation {
    let mut step = det_node_from_task("nwrite", "/unused", "symbol");
    step.side_effect = SideEffectClass::Irreversible;
    step.requires_approval = None;
    step.inputs = vec![InputBinding {
        source: InputSource::Constant {
            value: serde_json::json!(SECRET_ARG),
        },
        as_param: "symbol".into(),
        required: true,
        default: None,
    }];
    let node = exec_node(step);
    let exec = build_executor(TestToolHost::new(), TestModelHost::default());
    // An Irreversible node floors to RequireApproval (the approval floor), so the
    // result is AwaitingApproval; either way it carries the fully-built (sealed,
    // secret-bearing) prepared invocation we need for the store-level crash rows.
    match exec.prepare(&prepare_request(node, serde_json::json!({}))).await {
        PrepareResult::Ready(p) => p,
        PrepareResult::AwaitingApproval { prepared, .. } => prepared,
        other => panic!("expected a prepared write invocation, got {other:?}"),
    }
}

/// A catalog mapping every tool id to a tool carrying the given dangerous sinks.
struct SqlSinkCatalog {
    sinks: Vec<SinkClass>,
}
impl ExecutorCatalog for SqlSinkCatalog {
    fn tool(&self, tool_id: &str) -> Option<ResolvedTool> {
        Some(ResolvedTool {
            id: tool_id.to_string(),
            version: "1.0".into(),
            supports_status_query: true,
            supports_rollback: false,
            supports_commit_prepared: false,
            compensation_ref: None,
            sink_classes: self.sinks.clone(),
        })
    }
    fn model(&self, _model_id: &str) -> Option<ResolvedModel> {
        Some(ResolvedModel {
            provider: "local".into(),
            model: "llama".into(),
            config_hash: "cfg".into(),
            sink_classes: vec![SinkClass::StructuredData],
        })
    }
}

fn subject_far_future() -> ApprovalSubject {
    ApprovalSubject {
        run_id: "run-1".into(),
        graph_revision: 1,
        node_id: "n1".into(),
        invocation_generation: 0,
        executor_fingerprint: "ef-abc".into(),
        normalized_args_hash: "args-100".into(),
        idempotency_key_hash: Some("idem-1".into()),
        capability_grant_hash: "grant-1".into(),
        policy_hash: "policy-1".into(),
        expires_at: Utc::now() + ChronoDuration::hours(1),
    }
}

// ===========================================================================
// §7 ROW 1 — write-then-crash → Unknown.
// ===========================================================================

#[tokio::test]
async fn row01_write_then_crash_recovers_unknown() {
    let path = temp_db_path("row01_write_crash");
    let path_str = path.to_string_lossy().to_string();
    let prep = prepared_write_node().await;
    let invocation_id = interpreter_protocol::hash::canonical_hash(&prep.identity).unwrap();
    {
        let store = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
        store.seed_budget("run-1", budget(3)).unwrap();
        store.commit_invocation_start("run-1", &prep).unwrap();
        // DROP without a result tx — the network-timeout crash window.
    }
    let store2 = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
    let st = store2
        .recover_effect_state("run-1", &invocation_id, SideEffectClass::Irreversible)
        .unwrap();
    assert_eq!(
        st,
        EffectState::Unknown,
        "Irreversible Started∧¬Finished must recover Unknown (no blind retry)"
    );
    cleanup(&path);
}

// ===========================================================================
// §7 ROW 2 — pure/readonly crash → retryable (None).
// ===========================================================================

#[tokio::test]
async fn row02_pure_readonly_crash_is_retryable_none() {
    let path = temp_db_path("row02_pure_crash");
    let path_str = path.to_string_lossy().to_string();
    let prep = prepared_write_node().await;
    let invocation_id = interpreter_protocol::hash::canonical_hash(&prep.identity).unwrap();
    {
        let store = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
        store.seed_budget("run-1", budget(3)).unwrap();
        store.commit_invocation_start("run-1", &prep).unwrap();
    }
    let store2 = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
    for se in [SideEffectClass::Pure, SideEffectClass::ReadOnly] {
        let st = store2
            .recover_effect_state("run-1", &invocation_id, se)
            .unwrap();
        assert_eq!(st, EffectState::None, "{se:?} crash must be retryable None");
    }
    cleanup(&path);
}

// ===========================================================================
// §7 ROW 3 — tool finished but receipt lost (Started∧¬Finished) → Unknown.
// ===========================================================================

#[tokio::test]
async fn row03_receipt_lost_write_node_recovers_unknown() {
    let path = temp_db_path("row03_receipt_lost");
    let path_str = path.to_string_lossy().to_string();
    let prep = prepared_write_node().await;
    let invocation_id = interpreter_protocol::hash::canonical_hash(&prep.identity).unwrap();
    {
        let store = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
        store.seed_budget("run-1", budget(3)).unwrap();
        store.commit_invocation_start("run-1", &prep).unwrap();
        // tool ran (start committed) but died before commit_invocation_result.
    }
    let store2 = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
    for se in [SideEffectClass::Reversible, SideEffectClass::Irreversible] {
        let st = store2
            .recover_effect_state("run-1", &invocation_id, se)
            .unwrap();
        assert_eq!(st, EffectState::Unknown, "{se:?} lost-receipt must be Unknown");
    }
    cleanup(&path);
}

// ===========================================================================
// §7 ROW 4 — technical retry carries the SAME idempotency_key (spine-side).
// ===========================================================================

#[tokio::test]
async fn row04_technical_retry_reuses_idempotency_key() {
    let mut step = det_node_from_task("nwrite", "/symbol", "symbol");
    step.side_effect = SideEffectClass::Irreversible;
    step.requires_approval = None;
    step.inputs = vec![InputBinding {
        source: InputSource::Constant {
            value: serde_json::json!("X"),
        },
        as_param: "symbol".into(),
        required: true,
        default: None,
    }];
    let node = exec_node(step);
    let exec = build_executor(TestToolHost::new(), TestModelHost::default());

    let mut req1 = prepare_request(node.clone(), serde_json::json!({}));
    req1.attempt = 0;
    let mut req2 = prepare_request(node, serde_json::json!({}));
    req2.attempt = 1; // technical retry: attempt bumps, generation does NOT.

    // The Irreversible node floors to RequireApproval, so accept either result —
    // the prepared (and its idempotency_key) is built identically in both.
    let key_of = |r: PrepareResult| match r {
        PrepareResult::Ready(p) => p.idempotency_key,
        PrepareResult::AwaitingApproval { prepared, .. } => prepared.idempotency_key,
        other => panic!("expected a prepared invocation, got {other:?}"),
    };
    let k1 = key_of(exec.prepare(&req1).await);
    let k2 = key_of(exec.prepare(&req2).await);
    assert!(k1.is_some(), "write node must carry an idempotency_key");
    assert_eq!(k1, k2, "technical retry (same generation) reuses the key");
}

// ===========================================================================
// §7 ROW 5 — approval after args changed → invalidated.
// ===========================================================================

#[test]
fn row05_approval_invalidated_when_args_change() {
    let auth = test_authority();
    let signed = subject_far_future();
    let receipt = auth
        .sign(signed.clone(), ApprovalDecision::Approved, "alice")
        .unwrap();
    assert!(
        gate_admits(&auth, &receipt, &signed),
        "genuine receipt admits its own subject"
    );
    let mut changed = signed;
    changed.normalized_args_hash = "args-100000".into(); // 100 -> 100000
    assert!(
        !gate_admits(&auth, &receipt, &changed),
        "an arg-value change must invalidate the prior signed approval"
    );
}

// ===========================================================================
// §7 ROW 6 — approval suspend→resume runs the PERSISTED prepared (no re-prepare).
// ===========================================================================

#[tokio::test]
async fn row06_resume_runs_persisted_prepared_no_reprepare() {
    let store = in_memory_store();
    let tools = TestToolHost::new();
    let count = tools.invoke_count.clone();
    let spine = spine_with(store, tools, 10);
    spine.register_program(program("skill.appr", vec![irreversible_node("a")]));

    let status = spine
        .start(run_request("run-ap", "skill.appr", serde_json::json!({"symbol": "X"})))
        .await;
    assert!(matches!(status, QuiescentRunStatus::WaitingForHuman { .. }));
    assert_eq!(count.load(Ordering::SeqCst), 0, "no side effect before approval");

    let subject = spine
        .store()
        .load_prepared("run-ap", "a")
        .unwrap()
        .unwrap()
        .approval_subject
        .unwrap();
    let receipt = test_authority()
        .sign(subject, ApprovalDecision::Approved, "alice")
        .unwrap();
    let done = spine
        .resume(
            "run-ap",
            ExternalEvent {
                approval: Some(receipt),
                human_decision: None,
            },
        )
        .await;
    assert_eq!(done, QuiescentRunStatus::Completed);
    assert_eq!(count.load(Ordering::SeqCst), 1, "persisted prepared ran once");
}

// ===========================================================================
// §7 ROW 7 — prepare↔execute epoch drift → re-prepare (revalidate rejects).
// ===========================================================================

#[tokio::test]
async fn row07_epoch_drift_revalidate_rejects() {
    let mut step = det_node_from_task("a", "/symbol", "symbol");
    step.inputs = vec![InputBinding {
        source: InputSource::Constant {
            value: serde_json::json!("X"),
        },
        as_param: "symbol".into(),
        required: true,
        default: None,
    }];
    let node = exec_node(step);
    let exec = build_executor(TestToolHost::new(), TestModelHost::default());
    let prepared = match exec.prepare(&prepare_request(node, serde_json::json!({}))).await {
        PrepareResult::Ready(p) => p,
        other => panic!("expected Ready, got {other:?}"),
    };
    let mut drifted = prepared;
    drifted.policy_epoch = 999; // disagrees with the host's (1,1)
    assert!(
        exec.revalidate(&drifted).await.is_err(),
        "epoch drift between prepare and execute must fail revalidate (TOCTOU)"
    );
}

// ===========================================================================
// §7 ROW 8 — approval expired → not executed.
// ===========================================================================

#[test]
fn row08_expired_approval_does_not_admit() {
    let auth = test_authority();
    let mut subject = subject_far_future();
    subject.expires_at = Utc::now() - ChronoDuration::seconds(1);
    let receipt = auth
        .sign(subject.clone(), ApprovalDecision::Approved, "alice")
        .unwrap();
    assert!(
        !gate_admits(&auth, &receipt, &subject),
        "an expired subject must not admit, even with a valid signature"
    );
}

// ===========================================================================
// §7 ROW 9 — Model node needs approval (executor_fingerprint binds the model).
// ===========================================================================

#[tokio::test]
async fn row09_model_node_requiring_approval_binds_model_fingerprint() {
    use interpreter_protocol::approval::ApprovalRiskRule;
    use interpreter_protocol::graph::{ApprovalMode, ApprovalPolicy};

    let mut step = det_node_from_task("m", "/text", "text");
    step.kind = NodeKind::Semantic;
    step.side_effect = SideEffectClass::Pure;
    step.capability_ref = Some("llm.summarize".into());
    step.requires_approval = Some(ApprovalPolicy {
        reason: "model use".into(),
        mode: ApprovalMode::Always,
        risk_rule: ApprovalRiskRule::AnyRisk,
        ttl: Duration::from_secs(3600),
    });
    let node = exec_node(step);
    let exec = build_executor(TestToolHost::new(), TestModelHost::default());
    let prepared = match exec
        .prepare(&prepare_request(node, serde_json::json!({"text": "hi"})))
        .await
    {
        PrepareResult::AwaitingApproval { prepared, .. } => prepared,
        other => panic!("expected AwaitingApproval for a model node, got {other:?}"),
    };
    let subject = prepared.approval_subject.expect("model subject persisted");
    let model_identity = interpreter_protocol::invocation::ExecutorIdentity::Model {
        provider: "local".into(),
        model: "llama".into(),
        config_hash: "cfg".into(),
    };
    let expected = executor_fingerprint(&model_identity).unwrap();
    assert_eq!(
        subject.executor_fingerprint, expected,
        "the approval subject must bind the model's executor fingerprint"
    );
}

// ===========================================================================
// §7 ROW 10 — forged / tampered ApprovalReceipt → rejected.
// ===========================================================================

#[test]
fn row10_forged_or_tampered_receipt_rejected() {
    let auth = test_authority();
    let subject = subject_far_future();
    let receipt = auth
        .sign(subject.clone(), ApprovalDecision::Approved, "alice")
        .unwrap();

    // (a) Wrong key.
    let attacker = ApprovalAuthority::new("key-1", [9u8; 32]);
    let forged = attacker
        .sign(subject.clone(), ApprovalDecision::Approved, "mallory")
        .unwrap();
    assert!(!auth.verify(&forged), "wrong-key signature must fail verify");
    assert!(!gate_admits(&auth, &forged, &subject), "forged receipt must not admit");

    // (b) Tampered subject under a genuine signature.
    let mut tampered = receipt;
    tampered.subject.normalized_args_hash = "EVIL".into();
    assert!(
        !auth.verify(&tampered),
        "tampering the signed subject must break the MAC"
    );
}

// ===========================================================================
// §7 ROW 11 — Semantic non-Pure → rejected at validation.
// ===========================================================================

#[test]
fn row11_semantic_with_side_effect_rejected_at_validation() {
    let mut step = det_node_from_task("s", "/x", "x");
    step.kind = NodeKind::Semantic;
    step.side_effect = SideEffectClass::Irreversible; // illegal for Semantic
    let err = StructureValidator
        .validate_structure(&one_node_graph(exec_node(step)), &features_v1())
        .unwrap_err();
    assert!(
        matches!(err, GraphError::SemanticWithSideEffect(_)),
        "a Semantic node with a side effect must be rejected, got {err:?}"
    );
}

// ===========================================================================
// §7 ROW 12 — all-suspended → WaitingForHuman (no busy-spin).
// ===========================================================================

#[tokio::test]
async fn row12_all_suspended_returns_waiting_for_human() {
    let store = in_memory_store();
    let spine = spine_with(store, TestToolHost::new(), 10);
    spine.register_program(program("skill.appr", vec![irreversible_node("a")]));
    let status = spine
        .start(run_request("run-sus", "skill.appr", serde_json::json!({"symbol": "X"})))
        .await;
    match status {
        QuiescentRunStatus::WaitingForHuman { requests } => {
            assert!(!requests.is_empty(), "must surface a human request");
            assert!(matches!(requests[0], HumanRequest::Approval { .. }));
        }
        other => panic!("expected WaitingForHuman, got {other:?}"),
    }
}

// ===========================================================================
// §7 ROW 13 — audit/store has no plaintext args/secrets on disk.
// ===========================================================================

#[tokio::test]
async fn row13_sealed_prepared_has_no_plaintext_secret_on_disk() {
    let path = temp_db_path("row13_seal");
    let path_str = path.to_string_lossy().to_string();
    let prep = prepared_write_node().await;
    assert!(
        serde_json::to_string(&prep.normalized_args)
            .unwrap()
            .contains(SECRET_ARG),
        "fixture must actually carry the secret in plaintext args"
    );
    {
        let store = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
        store.seed_budget("run-1", budget(3)).unwrap();
        store.commit_invocation_start("run-1", &prep).unwrap();
    }
    let raw = std::fs::read(&path_str).unwrap();
    let hay = String::from_utf8_lossy(&raw);
    assert!(
        !hay.contains(SECRET_ARG),
        "the sealed prepared blob must not contain the plaintext secret on disk"
    );
    cleanup(&path);
}

// ===========================================================================
// §7 ROW 14 — multi-lock: two SharedRead coexist; ExclusiveWrite conflicts.
// ===========================================================================

#[test]
fn row14_multi_lock_shared_coexist_exclusive_conflicts() {
    use interpreter_protocol::graph::{AccessMode, ResolvedResourceClaim};
    let table = LockTable::new();
    let claim = |access| {
        vec![ResolvedResourceClaim {
            key: "db:accounts".into(),
            access,
        }]
    };

    // Two SharedRead owners coexist.
    let g1 = table
        .try_acquire("owner-1", &claim(AccessMode::SharedRead))
        .expect("first shared read");
    let g2 = table
        .try_acquire("owner-2", &claim(AccessMode::SharedRead))
        .expect("second shared read coexists");

    // ExclusiveWrite conflicts while reads are held.
    assert!(
        table
            .try_acquire("owner-3", &claim(AccessMode::ExclusiveWrite))
            .is_err(),
        "ExclusiveWrite must conflict with held SharedReads"
    );

    // Releasing ONE reader keeps the other (still blocks the writer).
    drop(g1);
    assert!(
        table
            .try_acquire("owner-3", &claim(AccessMode::ExclusiveWrite))
            .is_err(),
        "the surviving reader still blocks the writer"
    );

    // Releasing the last reader frees the resource for the writer.
    drop(g2);
    let _w = table
        .try_acquire("owner-3", &claim(AccessMode::ExclusiveWrite))
        .expect("writer acquires once all readers released");
}

// ===========================================================================
// §7 ROW 15 — Unknown + non-queryable tool → human (no busy-spin / fake retry).
// ===========================================================================

#[test]
fn row15_unknown_non_queryable_tool_requests_human() {
    let node = exec_node(det_node_from_task("a", "/x", "x"));
    let failure = FailureClass::PostconditionFailed("unconfirmed".into());
    let tool_recovery = ResolvedToolRecovery {
        supports_status_query: false, // CANNOT query status
        supports_rollback: false,
        supports_commit_prepared: false,
        compensation_ref: None,
    };
    let ctx = RecoveryContext {
        node: &node,
        attempt: 0,
        failure: &failure,
        receipt: None, // Unknown effect is forced below via tool_recovery + history
        alternatives: &[],
        history: &[],
        graph_revision: 1,
        is_required_output: true,
        tool_recovery: Some(&tool_recovery),
    };
    // For a no-receipt ctx the manager treats effect as None; to exercise the
    // Unknown+non-queryable branch we build a receipt carrying Unknown.
    let receipt = interpreter_protocol::invocation::ExecutionReceipt {
        invocation_id: "inv-1".into(),
        executor: interpreter_protocol::invocation::ExecutorIdentity::Tool {
            id: "t".into(),
            version: "1".into(),
        },
        attempt: 0,
        idempotency_key: None,
        effect_state: EffectState::Unknown,
        outcome: interpreter_protocol::invocation::NodeOutcome::Success(
            interpreter_protocol::data::DataEnvelope::trusted(
                serde_json::json!({}),
                vec![],
                vec![],
            ),
        ),
        sub: None,
    };
    let ctx = RecoveryContext {
        receipt: Some(&receipt),
        ..ctx
    };
    let action = DefaultRecoveryManager::new(budget(3)).recover(&ctx, &failure);
    assert!(
        matches!(action, RecoveryAction::RequestHumanDecision { .. }),
        "Unknown + non-queryable must request a human, got {action:?}"
    );
}

// ===========================================================================
// §7 ROW 16 — recovery op runs through the pipeline with its OWN receipt.
// ===========================================================================

#[tokio::test]
async fn row16_recovery_op_runs_through_pipeline_with_own_receipt() {
    let store = in_memory_store();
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
        features_v1(),
        LockTable::new(),
        budget(3),
    );
    let mut step = det_node_from_task("a", "/symbol", "symbol");
    step.side_effect = SideEffectClass::Reversible;
    step.inputs = vec![InputBinding {
        source: InputSource::Constant {
            value: serde_json::json!("X"),
        },
        as_param: "symbol".into(),
        required: true,
        default: None,
    }];
    step.postconditions = vec![ConditionSpec {
        kind: ConditionKind::Exists,
        json_pointer: "/never_present".into(),
        value: serde_json::json!(null),
    }];
    spine.register_program(program("skill.rec", vec![step]));
    let _ = spine
        .start(run_request("run-rec", "skill.rec", serde_json::json!({"symbol": "X"})))
        .await;

    let finished = spine
        .store()
        .count_trace("run-rec", |ev| matches!(ev, TraceEvent::InvocationFinished(_)));
    assert!(
        finished >= 1,
        "recovery op must leave its own InvocationFinished receipt, got {finished}"
    );
    let snap = spine.store().snapshot("run-rec").unwrap();
    assert!(
        !snap.pending_recoveries.is_empty(),
        "a recovery transition must be persisted (not a silent human downgrade)"
    );
}

// ===========================================================================
// §7 ROW 17 — taint: untrusted input into a Sql sink → Deny (node NOT executed).
// ===========================================================================

#[tokio::test]
async fn row17_untrusted_into_sql_sink_denies_and_does_not_execute() {
    let store = in_memory_store();
    let tools = TestToolHost::new();
    let count = tools.invoke_count.clone();
    let executor = DefaultNodeExecutor::new(
        tools,
        TestModelHost::default(),
        trusted_provenance(),
        Box::new(StubSecretResolver),
        Box::new(StubSecretMaterializer),
        Box::new(SqlSinkCatalog {
            sinks: vec![SinkClass::Sql],
        }),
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
        features_v1(),
        LockTable::new(),
        budget(10),
    );
    // A Required node reading an UNTRUSTED Task input into the Sql-sink tool.
    spine.register_program(program(
        "skill.sql",
        vec![det_node_from_task("a", "/evil", "query")],
    ));
    let status = spine
        .start(run_request(
            "run-sql",
            "skill.sql",
            serde_json::json!({"evil": "'; DROP TABLE accounts; --"}),
        ))
        .await;
    assert!(
        matches!(status, QuiescentRunStatus::Failed(_)),
        "a Denied required node must terminate the run, got {status:?}"
    );
    assert_eq!(
        count.load(Ordering::SeqCst),
        0,
        "a taint-denied node must NOT execute the tool"
    );
}

// ===========================================================================
// §7 ROW 18 — postcondition not met → NeedsRecovery (not Pass).
// ===========================================================================

#[tokio::test]
async fn row18_failed_postcondition_routes_to_recovery_not_pass() {
    let store = in_memory_store();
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
        features_v1(),
        LockTable::new(),
        budget(3),
    );
    let mut step = det_node_from_task("a", "/symbol", "symbol");
    step.side_effect = SideEffectClass::Reversible;
    step.inputs = vec![InputBinding {
        source: InputSource::Constant {
            value: serde_json::json!("X"),
        },
        as_param: "symbol".into(),
        required: true,
        default: None,
    }];
    step.postconditions = vec![ConditionSpec {
        kind: ConditionKind::Exists,
        json_pointer: "/never_present".into(),
        value: serde_json::json!(null),
    }];
    spine.register_program(program("skill.pc", vec![step]));
    let _ = spine
        .start(run_request("run-pc", "skill.pc", serde_json::json!({"symbol": "X"})))
        .await;
    let needs_recovery = spine.store().count_trace("run-pc", |ev| {
        matches!(ev, TraceEvent::Decision(DecisionKind::NeedsRecovery))
    });
    let pass = spine
        .store()
        .count_trace("run-pc", |ev| matches!(ev, TraceEvent::Decision(DecisionKind::Pass)));
    assert!(
        needs_recovery >= 1,
        "a failed postcondition must record a NeedsRecovery decision"
    );
    assert_eq!(pass, 0, "a failed postcondition must NOT be recorded as Pass");
}

// ===========================================================================
// §7 ROW 19 — downstream node consumes upstream output (real DAG) end-to-end.
// ===========================================================================

#[tokio::test]
async fn row19_downstream_consumes_upstream_output_real_dag() {
    let store = in_memory_store();
    let tools = TestToolHost::new();
    let count = tools.invoke_count.clone();
    let spine = spine_with(store, tools, 10);
    spine.register_program(program(
        "skill.dag",
        vec![
            det_node_from_task("a", "/symbol", "symbol"),
            det_node_from_node("b", "a", "/node", "upstream_param"),
        ],
    ));
    let status = spine
        .start(run_request("run-dag", "skill.dag", serde_json::json!({"symbol": "X"})))
        .await;
    assert_eq!(status, QuiescentRunStatus::Completed);
    assert_eq!(count.load(Ordering::SeqCst), 2, "both nodes ran once");
    let b_out = spine
        .store()
        .load_output_envelope("run-dag", "b")
        .unwrap()
        .expect("b output");
    assert_eq!(
        b_out.value.pointer("/echo/upstream_param").unwrap(),
        &serde_json::json!("a"),
        "downstream node must observe the REAL upstream value"
    );
}

// ===========================================================================
// §7 ROW 20 — step budget exhausted → Failed(StepExhausted).
// ===========================================================================

#[tokio::test]
async fn row20_step_budget_exhausted_fails_step_exhausted() {
    let store = in_memory_store();
    let spine = spine_with(store, TestToolHost::new(), 0);
    spine.register_program(program("skill.one", vec![det_node_from_task("a", "/symbol", "symbol")]));
    let status = spine
        .start(run_request("run-0", "skill.one", serde_json::json!({"symbol": "X"})))
        .await;
    assert_eq!(status, QuiescentRunStatus::Failed(Termination::StepExhausted));
}

// ===========================================================================
// §7 ROW 21 — restart same run_id → no double side effects.
// ===========================================================================

#[tokio::test]
async fn row21_restart_same_run_id_no_double_side_effects() {
    let store = in_memory_store();
    let tools = TestToolHost::new();
    let count = tools.invoke_count.clone();
    let spine = spine_with(store, tools, 10);
    spine.register_program(program("skill.one", vec![det_node_from_task("a", "/symbol", "symbol")]));
    let req = run_request("run-idem", "skill.one", serde_json::json!({"symbol": "X"}));

    let s1 = spine.start(req.clone()).await;
    assert_eq!(s1, QuiescentRunStatus::Completed);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let s2 = spine.start(req).await;
    assert_eq!(s2, QuiescentRunStatus::Completed);
    assert_eq!(count.load(Ordering::SeqCst), 1, "restart must not re-run side effects");
}

// ===========================================================================
// §7 ROW 22 — WAL-start failure → execute NOT called (RecoveryRunner via `?`).
// ===========================================================================

#[tokio::test]
async fn row22_wal_start_failure_means_execute_not_called() {
    // step=0 ⇒ commit_invocation_start Err(StepExhausted) BEFORE execute.
    let store = in_memory_store();
    store.seed_budget("run-w", budget(0)).unwrap();
    let tools = TestToolHost::new();
    let count = tools.invoke_count.clone();
    let executor = build_executor(tools, TestModelHost::default());
    let locks = LockTable::new();
    let runner = RecoveryRunner::new(&executor, &store);
    let op = RecoveryInvocation {
        parent_invocation_id: "inv-1".into(),
        kind: RecoveryOperationKind::QueryStatus,
        capability_ref: "tool.query".into(),
    };
    let outcome = runner.run("run-w", &op, "rec-1", &locks).await;
    assert!(outcome.is_err(), "WAL-start failure must propagate as Err");
    assert_eq!(
        count.load(Ordering::SeqCst),
        0,
        "execute must NOT be called when the WAL-start tx fails"
    );
}

// ===========================================================================
// §7 ROW 23 — crash-then-resume continues from snapshot (file-backed).
// ===========================================================================

#[tokio::test]
async fn row23_crash_then_resume_continues_from_snapshot() {
    let path = temp_db_path("row23_crash_resume");
    let path_str = path.to_string_lossy().to_string();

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
        // DROP (crash).
    }
    {
        let store = SqliteRunStore::open(&path_str, LocalKeyProtector::dev()).unwrap();
        let tools = TestToolHost::new();
        let count = tools.invoke_count.clone();
        // Fresh spine, no program registered — resume rebuilds from the snapshot.
        let spine = spine_with(store, tools, 10);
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
        assert_eq!(count.load(Ordering::SeqCst), 1, "resumed node ran exactly once");
    }
    cleanup(&path);
}

// ===========================================================================
// §7 DEFERRED — SubAgent execution: v1 rejects at validation (the implemented
// behavior). Sub-call execution semantics ("子 Agent 含 Unknown 子调用" / "子
// Agent 异常退出") are DEFERRED (coverage map). We assert the real v1 reject.
// ===========================================================================

#[test]
fn deferred_subagent_node_rejected_at_validation() {
    let mut step = det_node_from_task("sub", "/x", "x");
    step.kind = NodeKind::SubAgent;
    let err = StructureValidator
        .validate_structure(&one_node_graph(exec_node(step)), &features_v1())
        .unwrap_err();
    assert!(
        matches!(err, GraphError::UnsupportedNodeKind(NodeKind::SubAgent)),
        "v1 rejects SubAgent at structure validation, got {err:?}"
    );
}

// §7 DEFERRED — TraceReplay / ReExecution engine: out of v1 scope. No fake test.
#[test]
#[ignore = "DEFERRED: TraceReplay/ReExecution engine is a v1 follow-up (see SP-A-coverage.md)"]
fn deferred_trace_replay_reexecution() {
    // Intentionally empty — the replay/re-execution engine does not exist in v1.
}
