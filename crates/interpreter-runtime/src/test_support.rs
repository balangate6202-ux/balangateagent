//! Test doubles + builders for the `Spine` loop tests (Task 7.1).
//!
//! Reusable across the integration tests in `interpreter.rs`: a counting
//! [`TestToolHost`] (so restart-idempotency can assert the side-effecting invoke
//! count does not double), a [`TestModelHost`] that echoes a fixed JSON body, a
//! permissive [`StubCatalog`]/[`StubSecretResolver`]/[`StubSecretMaterializer`],
//! an all-`Allow` [`PartyPolicies`] config, and helpers to assemble a `Spine` over
//! an in-memory or temp-file [`SqliteRunStore`] plus a small `SkillProgram`.
//!
//! These are deliberately defined in a non-`cfg(test)` module (gated only by
//! `pub(crate)`) so both the unit tests and any future integration harness can
//! reuse them; the `executor.rs` doubles are `cfg(test)`-private and not visible
//! here, so we define minimal independent ones.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};

use agent_contracts::CapabilityAxis;
use interpreter_protocol::approval::SinkClass;
use interpreter_protocol::budget::BudgetLedger;
use interpreter_protocol::data::{DataEnvelope, TrustLevel};
use interpreter_protocol::graph::{
    ApprovalPolicy, ApprovalMode, InputBinding, InputSource, NodeCriticality, NodeKind,
    SideEffectClass,
};
use interpreter_protocol::approval::ApprovalRiskRule;
use interpreter_protocol::invocation::{
    EffectState, ExecutionReceipt, ExecutorIdentity, NodeOutcome, PreparedInvocation,
};
use interpreter_protocol::program::{ProgramProvenance, SignatureStatus, SkillProgram, SkillStep};
use interpreter_protocol::traits::{
    ModelSet, ResolutionContext, ResolvedModel, ResolvedTool, ScopeSets, SecretError,
    SecretMaterial, SecretMaterializer, SecretResolver, ToolSet,
};

use crate::approval::ApprovalAuthority;
use crate::executor::{DefaultNodeExecutor, ModelHost, ToolHost};
use crate::resolver::ExecutorCatalog;
use crate::policy::{PartyPolicies, PartyPolicy};
use crate::store::{LocalKeyProtector, SqliteRunStore};

/// A fixed clock for deterministic `prepared_at`/`expires_at` in tests.
pub fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 28, 12, 0, 0).unwrap()
}

// ---------------------------------------------------------------------------
// ToolHost — counts invocations so restart-idempotency is assertable
// ---------------------------------------------------------------------------

/// A `ToolHost` that records how many times `invoke` ran (the side effect) and
/// returns a fixed `Success` envelope carrying the bound `value` arg (so a
/// downstream node can prove it received the upstream value — DAG binding).
#[derive(Clone)]
pub struct TestToolHost {
    pub invoke_count: Arc<AtomicU64>,
    epochs: (u64, u64),
    present: bool,
}

impl Default for TestToolHost {
    fn default() -> Self {
        Self {
            invoke_count: Arc::new(AtomicU64::new(0)),
            epochs: (1, 1),
            present: true,
        }
    }
}

impl TestToolHost {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many times the side-effecting `invoke` has run.
    pub fn count(&self) -> u64 {
        self.invoke_count.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ToolHost for TestToolHost {
    async fn invoke(
        &self,
        inv: &PreparedInvocation,
        _secret_material: &[SecretMaterial],
    ) -> ExecutionReceipt {
        self.invoke_count.fetch_add(1, Ordering::SeqCst);
        // Echo the bound args back as the output value so a downstream node that
        // binds this node's output observes the REAL upstream value.
        let output = serde_json::json!({
            "echo": inv.normalized_args.clone(),
            "node": inv.identity.node_id.clone(),
        });
        ExecutionReceipt {
            invocation_id: invocation_id_of(&inv.executor),
            executor: identity_of(&inv.executor),
            attempt: 0,
            idempotency_key: inv.idempotency_key.clone(),
            effect_state: EffectState::Committed,
            outcome: NodeOutcome::Success(DataEnvelope::trusted(output, vec![], vec![])),
            sub: None,
        }
    }
    async fn epochs(&self) -> (u64, u64) {
        self.epochs
    }
    async fn tool_present(&self, _executor: &ExecutorIdentity) -> bool {
        self.present
    }
}

/// A `ToolHost` whose first `invoke` returns `effect_state = None` + a retriable
/// `ExecutionError` (so the evaluator yields `NeedsRecovery`/the manager yields
/// `RetrySameNode`), then succeeds. Used by the recovery-advances test.
#[derive(Clone)]
pub struct FlakyToolHost {
    pub invoke_count: Arc<AtomicU64>,
}

impl Default for FlakyToolHost {
    fn default() -> Self {
        Self {
            invoke_count: Arc::new(AtomicU64::new(0)),
        }
    }
}

#[async_trait]
impl ToolHost for FlakyToolHost {
    async fn invoke(
        &self,
        inv: &PreparedInvocation,
        _secret_material: &[SecretMaterial],
    ) -> ExecutionReceipt {
        let n = self.invoke_count.fetch_add(1, Ordering::SeqCst);
        let outcome = if n == 0 {
            NodeOutcome::ExecutionError(interpreter_protocol::invocation::ExecutionError {
                kind: "transient".into(),
                message: "flaky".into(),
                retriable: true,
            })
        } else {
            NodeOutcome::Success(DataEnvelope::trusted(
                serde_json::json!({"ok": true}),
                vec![],
                vec![],
            ))
        };
        ExecutionReceipt {
            invocation_id: invocation_id_of(&inv.executor),
            executor: identity_of(&inv.executor),
            attempt: 0,
            idempotency_key: inv.idempotency_key.clone(),
            // None ⇒ RetrySameNode is permitted (no real effect happened).
            effect_state: EffectState::None,
            outcome,
            sub: None,
        }
    }
    async fn epochs(&self) -> (u64, u64) {
        (1, 1)
    }
    async fn tool_present(&self, _executor: &ExecutorIdentity) -> bool {
        true
    }
}

/// A `ToolHost` whose `invoke` returns `effect_state = Unknown` + a `Success`
/// outcome. Paired with a node that has a failing postcondition, the evaluator
/// yields `NeedsRecovery(PostconditionFailed)`; the manager (seeing Unknown +
/// status-queryable tool) routes to `QueryInvocationStatus`, which the spine
/// dispatches through `RecoveryRunner` (its own receipt) — NOT a human downgrade.
#[derive(Clone, Default)]
pub struct UnknownEffectToolHost {
    pub invoke_count: Arc<AtomicU64>,
}

#[async_trait]
impl ToolHost for UnknownEffectToolHost {
    async fn invoke(
        &self,
        inv: &PreparedInvocation,
        _secret_material: &[SecretMaterial],
    ) -> ExecutionReceipt {
        self.invoke_count.fetch_add(1, Ordering::SeqCst);
        ExecutionReceipt {
            invocation_id: invocation_id_of(&inv.executor),
            executor: identity_of(&inv.executor),
            attempt: 0,
            idempotency_key: inv.idempotency_key.clone(),
            effect_state: EffectState::Unknown,
            outcome: NodeOutcome::Success(DataEnvelope::trusted(
                serde_json::json!({"ok": true}),
                vec![],
                vec![],
            )),
            sub: None,
        }
    }
    async fn epochs(&self) -> (u64, u64) {
        (1, 1)
    }
    async fn tool_present(&self, _executor: &ExecutorIdentity) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// ModelHost
// ---------------------------------------------------------------------------

/// A `ModelHost` that returns a fixed JSON object.
#[derive(Clone)]
pub struct TestModelHost {
    output: serde_json::Value,
}

impl Default for TestModelHost {
    fn default() -> Self {
        Self {
            output: serde_json::json!({"summary": "ok"}),
        }
    }
}

#[async_trait]
impl ModelHost for TestModelHost {
    async fn complete(
        &self,
        _prompt: &str,
        _output_schema: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        Ok(self.output.clone())
    }
    fn identity(&self) -> ExecutorIdentity {
        ExecutorIdentity::Model {
            provider: "local".into(),
            model: "llama".into(),
            config_hash: "cfg".into(),
        }
    }
    async fn epochs(&self) -> (u64, u64) {
        (1, 1)
    }
    async fn model_present(&self, _executor: &ExecutorIdentity) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// Secret + catalog stubs
// ---------------------------------------------------------------------------

/// Resolves any secret id to a `{secret_ref, secret_version, secret_digest}` ref.
pub struct StubSecretResolver;
impl SecretResolver for StubSecretResolver {
    fn resolve_ref(&self, secret_id: &str) -> Result<serde_json::Value, SecretError> {
        Ok(serde_json::json!({
            "secret_ref": secret_id,
            "secret_version": "v1",
            "secret_digest": "d1",
        }))
    }
}

/// Materializes a secret at any version/digest (tests don't pin).
pub struct StubSecretMaterializer;
impl SecretMaterializer for StubSecretMaterializer {
    fn materialize_exact(
        &self,
        secret_ref: &str,
        version: &str,
        expected_digest: &str,
    ) -> Result<SecretMaterial, SecretError> {
        Ok(SecretMaterial {
            secret_ref: secret_ref.to_string(),
            version: version.to_string(),
            digest: expected_digest.to_string(),
            material: b"SECRET".to_vec(),
        })
    }
}

/// A catalog returning a permissive tool/model for any id (no dangerous sinks, so
/// the taint policy does not gate the happy path).
pub struct StubCatalog;
impl ExecutorCatalog for StubCatalog {
    fn tool(&self, tool_id: &str) -> Option<ResolvedTool> {
        Some(ResolvedTool {
            id: tool_id.to_string(),
            version: "1.0".into(),
            supports_status_query: true,
            supports_rollback: false,
            supports_commit_prepared: false,
            compensation_ref: None,
            sink_classes: vec![SinkClass::StructuredData],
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

// ---------------------------------------------------------------------------
// Config builders
// ---------------------------------------------------------------------------

/// Six all-permissive scope sets (resolution never fails for missing scope).
pub fn permissive_ctx() -> ResolutionContext {
    let all = || ScopeSets {
        tools: ToolSet { allowed: None },
        models: ModelSet { allowed: None },
    };
    ResolutionContext {
        system: all(),
        tenant: all(),
        user: all(),
        skill: all(),
        delegation: all(),
        environment: all(),
    }
}

/// All-`Allow` party policies (so only the node's own approval/Irreversible floor
/// or taint can trigger `RequireApproval`).
pub fn all_allow_parties() -> PartyPolicies {
    PartyPolicies {
        system: PartyPolicy::allow(),
        tenant: PartyPolicy::allow(),
        user: PartyPolicy::allow(),
        tool: PartyPolicy::allow(),
        environment: PartyPolicy::allow(),
    }
}

/// A `SignedTrusted` provenance (constants are `Trusted+SkillSupplied`).
pub fn trusted_provenance() -> ProgramProvenance {
    ProgramProvenance {
        publisher_id: "pub.x".into(),
        signature_status: SignatureStatus::SignedTrusted,
        trust: TrustLevel::Trusted,
        checksum: "c".into(),
    }
}

/// A keyed approval authority for sign/verify in tests.
pub fn test_authority() -> ApprovalAuthority {
    ApprovalAuthority::new("key-1", [7u8; 32])
}

// ---------------------------------------------------------------------------
// Node / program builders
// ---------------------------------------------------------------------------

/// A Deterministic node `id` reading a single Task input pointer into `as_param`.
pub fn det_node_from_task(id: &str, json_pointer: &str, as_param: &str) -> SkillStep {
    SkillStep {
        id: id.into(),
        kind: NodeKind::Deterministic,
        capability_ref: Some("market.quote".into()),
        capability: vec![CapabilityAxis::Read],
        inputs: vec![InputBinding {
            source: InputSource::Task {
                json_pointer: json_pointer.into(),
            },
            as_param: as_param.into(),
            required: true,
            default: None,
        }],
        output_schema: serde_json::json!({"type": "object"}),
        side_effect: SideEffectClass::ReadOnly,
        resource_claims: vec![],
        timeout: Duration::from_secs(30),
        criticality: NodeCriticality::Required,
        requires_approval: None,
        preconditions: vec![],
        postconditions: vec![],
        evaluator_ref: None,
    }
}

/// A Deterministic node `id` reading `from_node`'s output at `json_pointer`.
pub fn det_node_from_node(
    id: &str,
    from_node: &str,
    json_pointer: &str,
    as_param: &str,
) -> SkillStep {
    let mut step = det_node_from_task(id, "/unused", as_param);
    step.inputs = vec![InputBinding {
        source: InputSource::Node {
            node_id: from_node.into(),
            json_pointer: json_pointer.into(),
        },
        as_param: as_param.into(),
        required: true,
        default: None,
    }];
    step
}

/// Wrap steps into a `SkillProgram` with trusted provenance.
pub fn program(skill_id: &str, steps: Vec<SkillStep>) -> SkillProgram {
    SkillProgram {
        skill_id: skill_id.into(),
        skill_version: "1.0.0".into(),
        program_checksum: "deadbeef".into(),
        provenance: trusted_provenance(),
        steps,
    }
}

/// Make an Irreversible Deterministic node (triggers the approval floor).
pub fn irreversible_node(id: &str) -> SkillStep {
    let mut step = det_node_from_task(id, "/symbol", "symbol");
    step.side_effect = SideEffectClass::Irreversible;
    step.requires_approval = Some(ApprovalPolicy {
        reason: "trade".into(),
        mode: ApprovalMode::OncePerInvocation,
        risk_rule: ApprovalRiskRule::MediumOrAbove,
        ttl: Duration::from_secs(3600),
    });
    step
}

/// A default four-pool budget with `step` steps.
pub fn budget(step: u32) -> BudgetLedger {
    BudgetLedger {
        step,
        retrieval: 10,
        retry: 10,
        replan: 10,
    }
}

// ---------------------------------------------------------------------------
// Store + executor builders
// ---------------------------------------------------------------------------

/// An in-memory store (for non-crash logic tests).
pub fn in_memory_store() -> SqliteRunStore<LocalKeyProtector> {
    SqliteRunStore::open_in_memory(LocalKeyProtector::dev()).expect("open in-memory store")
}

/// A unique temp-file DB path (closed handles + WAL siblings reopened by crash
/// tests). Nanos + a counter so parallel tests never collide.
pub fn temp_db_path(tag: &str) -> std::path::PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let mut dir = std::env::temp_dir();
    dir.push(format!("sp_a_spine_{tag}_{nanos}_{n}.sqlite"));
    dir
}

/// Remove a temp DB and its WAL/SHM siblings.
pub fn cleanup(path: &std::path::Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(format!("{}-wal", path.display()));
    let _ = std::fs::remove_file(format!("{}-shm", path.display()));
}

/// Build a `DefaultNodeExecutor` over the given hosts + all-permissive config.
pub fn build_executor<T: ToolHost, M: ModelHost>(
    tools: T,
    model: M,
) -> DefaultNodeExecutor<T, M> {
    DefaultNodeExecutor::new(
        tools,
        model,
        trusted_provenance(),
        Box::new(StubSecretResolver),
        Box::new(StubSecretMaterializer),
        Box::new(StubCatalog),
        all_allow_parties(),
        permissive_ctx(),
        fixed_now,
    )
}

// ---------------------------------------------------------------------------
// Small local helpers (mirror executor.rs identity derivation)
// ---------------------------------------------------------------------------

fn identity_of(target: &interpreter_protocol::invocation::ExecutorTarget) -> ExecutorIdentity {
    use interpreter_protocol::invocation::ExecutorTarget;
    match target {
        ExecutorTarget::Tool(tool) => ExecutorIdentity::Tool {
            id: tool.id.clone(),
            version: tool.version.clone(),
        },
        ExecutorTarget::Model(model) => ExecutorIdentity::Model {
            provider: model.provider.clone(),
            model: model.model.clone(),
            config_hash: model.config_hash.clone(),
        },
        ExecutorTarget::SubAgent(p) => ExecutorIdentity::SubAgent {
            child_run_id: p.profile_id.clone(),
        },
    }
}

/// `invocation_id = canonical_hash(&identity_of(target))` — matches the store's
/// `invocation_id_of`, so `recover_effect_state` can pair Started/Finished.
fn invocation_id_of(target: &interpreter_protocol::invocation::ExecutorTarget) -> String {
    // The store pairs on canonical_hash(&prepared.identity), but the receipt's
    // invocation_id is informational for the spine; we use the executor identity
    // hash here (the value is not load-bearing for the happy/recovery paths).
    interpreter_protocol::hash::canonical_hash(&identity_of(target)).unwrap_or_default()
}

/// Build `upstream` map (node_id -> envelope) for direct prepare-level tests.
pub fn upstream(pairs: Vec<(&str, DataEnvelope)>) -> BTreeMap<String, DataEnvelope> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}
