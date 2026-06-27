//! Support types, error enums and the SP-A trait surface — spec §2.6, plan §A.
//!
//! This module is types + trait *signatures* only (Phase 1). No algorithm bodies
//! — those live in `interpreter-runtime` (Phase 3–7). Only `NodeExecutor` and
//! `Interpreter` are `async`; the rest are sync.

use agent_contracts::CapabilityAxis;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::approval::{EffectivePolicyDecision, HumanRequest, PolicyDecision, SinkClass};
use crate::budget::BudgetDelta;
use crate::data::{DataEnvelope, TaintLabel, TrustLevel};
use crate::graph::{ExecGraph, ExecNode, InputBinding, NodeKind, NodeState};
use crate::invocation::{
    EffectState, ExecutionReceipt, ExecutorTarget, PrepareRequest, PrepareResult,
    PreparedInvocation,
};
use crate::recovery::{FailureClass, PendingRecovery, RecoveryAction, RecoveryContext, Verdict};
use crate::run::{RunSnapshot, RuntimeFeatures};

// ---------------------------------------------------------------------------
// Capability grant + evidence (plan §A2)
// ---------------------------------------------------------------------------

/// Six per-scope hashes proving a grant came from the scope intersection, not an
/// ad-hoc construction (plan §A2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantEvidence {
    pub system_hash: String,
    pub tenant_hash: String,
    pub user_hash: String,
    pub skill_hash: String,
    pub delegation_hash: String,
    pub environment_hash: String,
}

/// An authority grant for a resolved executor (tool OR model). `capability_grant_hash
/// = canonical_hash(&grant)` covers `target` + `evidence`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityGrant {
    pub target: ExecutorTarget,
    pub axes: Vec<CapabilityAxis>,
    pub evidence: GrantEvidence,
}

/// Current authority envelope (used by `PolicyValidator::validate_authority_delta`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityEnvelope {
    pub policy_epoch: u64,
    pub authority_epoch: u64,
    pub axes: Vec<CapabilityAxis>,
}

// ---------------------------------------------------------------------------
// Resolved executors + resolution context (plan §A2)
// ---------------------------------------------------------------------------

/// A resolved tool with its recovery capabilities + sink classes (plan §A2/§A4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedTool {
    pub id: String,
    pub version: String,
    pub supports_status_query: bool,
    pub supports_rollback: bool,
    pub supports_commit_prepared: bool,
    pub compensation_ref: Option<String>,
    pub sink_classes: Vec<SinkClass>,
}

/// A resolved model with its sink classes (plan §A2/§A4).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedModel {
    pub provider: String,
    pub model: String,
    pub config_hash: String,
    pub sink_classes: Vec<SinkClass>,
}

/// Result of executor resolution (plan §A2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResolvedExecutor {
    Tool {
        tool: ResolvedTool,
        grant: CapabilityGrant,
    },
    Model {
        model: ResolvedModel,
        grant: CapabilityGrant,
    },
}

/// The set of tools available within a scope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSet {
    /// `None` ⇒ ALL (e.g. an absent delegation limit).
    pub allowed: Option<Vec<String>>,
}

/// The set of models available within a scope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSet {
    /// `None` ⇒ ALL.
    pub allowed: Option<Vec<String>>,
}

/// Per-scope available sets for BOTH tools and models (plan §A2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeSets {
    pub tools: ToolSet,
    pub models: ModelSet,
}

/// Six available-sets — one per authority scope (plan §A2).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolutionContext {
    pub system: ScopeSets,
    pub tenant: ScopeSets,
    pub user: ScopeSets,
    pub skill: ScopeSets,
    pub delegation: ScopeSets,
    pub environment: ScopeSets,
}

/// The task specification a run is seeded from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSpec {
    pub task_id: String,
    pub inputs: serde_json::Value,
}

// ---------------------------------------------------------------------------
// Secret materialization (plan §A11) + payload protection (plan §A9)
// ---------------------------------------------------------------------------

/// A sealed payload (ciphertext + key/nonce/hash). v1 may ship a local-key
/// protector; the seam guarantees "not a SecretRef" never means "plaintext to disk".
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptedPayload {
    pub ciphertext: Vec<u8>,
    pub key_id: String,
    pub nonce: Vec<u8>,
    pub payload_hash: String,
}

/// Materialized secret bytes pinned to an exact version/digest (plan §A11). Never
/// enters trace/args.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretMaterial {
    pub secret_ref: String,
    pub version: String,
    pub digest: String,
    pub material: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Error enums (spec §10 — defined in SP-A)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompileError {
    UnknownSkill(String),
    InvalidStep(String),
    ChecksumMismatch,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResolveError {
    NotInIntersection { scope: String, target: String },
    AxisDenied { scope: String },
    UnsupportedNodeKind(NodeKind),
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GraphError {
    Cycle(String),
    DanglingBinding { node_id: String, detail: String },
    SemanticWithSideEffect(String),
    CriticalityDependency { node_id: String, detail: String },
    UnsupportedNodeKind(NodeKind),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransitionError {
    MutatesDone(String),
    DeletesCommitted(String),
    RevivesBlocked(String),
    BaseMismatch,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolicyError {
    AuthorityEscalation(String),
    BudgetEscalation(String),
    VoidsApproval(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StoreError {
    StepExhausted,
    NotFound(String),
    Conflict(String),
    Io(String),
    ResultPersistenceUnknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BindError {
    MissingRequired { param: String },
    PointerMiss { param: String, json_pointer: String },
    SecretUnavailable { secret_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProtError {
    Seal(String),
    Open(String),
    KeyUnavailable(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SecretError {
    NotFound(String),
    VersionMismatch { expected: String, found: String },
    DigestMismatch,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecoveryRunError {
    ResultPersistenceUnknown,
    PrepareFailed(String),
    Store(StoreError),
}

// ---------------------------------------------------------------------------
// Binder support (plan §A3)
// ---------------------------------------------------------------------------

/// A bound value — present (with envelope) or omitted (optional, no default).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BoundValue {
    Present {
        value: serde_json::Value,
        envelope: DataEnvelope,
    },
    Omitted,
}

// ---------------------------------------------------------------------------
// Traits — signatures only
// ---------------------------------------------------------------------------

/// Compiles a typed Skill program into an `ExecGraph` (sync). Generic over the
/// program type so the protocol does not depend on the legacy `SkillManifest`.
pub trait SkillCompiler {
    type Program;
    fn compile(
        &self,
        program: &Self::Program,
        task: &TaskSpec,
    ) -> Result<ExecGraph, CompileError>;
}

/// Resolves an `InputBinding` to an owned value + envelope (plan §A3).
pub trait ParameterBinder {
    fn resolve_binding(
        &self,
        binding: &InputBinding,
        task_inputs: &serde_json::Value,
        upstream: &std::collections::BTreeMap<String, DataEnvelope>,
    ) -> Result<BoundValue, BindError>;
}

/// Resolves an executor for a node by NodeKind with six-scope grant (plan §A2).
pub trait ExecutorResolver {
    fn resolve(
        &self,
        node: &ExecNode,
        ctx: &ResolutionContext,
    ) -> Result<ResolvedExecutor, ResolveError>;
}

/// Combines multi-party policy into an `EffectivePolicyDecision` (plan §A4).
pub trait PolicyEngine {
    fn decide(
        &self,
        node: &ExecNode,
        executor: &ResolvedExecutor,
        arg_envelopes: &std::collections::BTreeMap<String, DataEnvelope>,
    ) -> EffectivePolicyDecision;
}

/// SinkClass-keyed taint policy contributing a `PolicyDecision` (plan §A4).
pub trait TaintPolicy {
    fn evaluate(
        &self,
        trust: TrustLevel,
        taint: &[TaintLabel],
        sink: SinkClass,
    ) -> PolicyDecision;
}

/// Domain post/precondition evaluation (sync).
pub trait Evaluator {
    fn evaluate(&self, node: &ExecNode, receipt: &ExecutionReceipt) -> Verdict;
}

/// Produces a recovery intent for a failure (sync, plan §A13).
pub trait RecoveryManager {
    fn recover(&self, ctx: &RecoveryContext, failure: &FailureClass) -> RecoveryAction;
}

/// The single authoritative budget + atomic WAL/recovery store (sync, plan §A8).
pub trait RunStore {
    /// Tx ONE (atomic): persist `prepared`, node→Running, consume Step, append
    /// `InvocationStarted`. `Err(StepExhausted)` WITHOUT decrement.
    fn commit_invocation_start(
        &self,
        run_id: &str,
        prepared: &PreparedInvocation,
    ) -> Result<(), StoreError>;

    /// Tx TWO (atomic): `InvocationFinished(receipt)` + Decision + new state +
    /// budget delta — all in ONE tx.
    fn commit_invocation_result(
        &self,
        run_id: &str,
        node_id: &str,
        receipt: &ExecutionReceipt,
        decision: crate::trace::DecisionKind,
        new_state: NodeState,
        budget: &BudgetDelta,
    ) -> Result<(), StoreError>;

    /// Recovery (atomic): budget delta + `PendingRecovery{Planned}` + node state +
    /// optional `HumanRequest` + Decision.
    fn commit_recovery_transition(
        &self,
        run_id: &str,
        node_id: &str,
        action: &RecoveryAction,
        budget: &BudgetDelta,
        new_state: NodeState,
        human: Option<&HumanRequest>,
        decision: crate::trace::DecisionKind,
        recovery_id: &str,
    ) -> Result<(), StoreError>;

    fn set_recovery_state(
        &self,
        run_id: &str,
        recovery_id: &str,
        state: crate::recovery::RecoveryDispatchState,
    ) -> Result<(), StoreError>;

    fn load_prepared(
        &self,
        run_id: &str,
        node_id: &str,
    ) -> Result<Option<PreparedInvocation>, StoreError>;

    fn snapshot(&self, run_id: &str) -> Result<RunSnapshot, StoreError>;

    fn recover_effect_state(
        &self,
        run_id: &str,
        invocation_id: &str,
        se: crate::graph::SideEffectClass,
    ) -> Result<EffectState, StoreError>;
}

/// Seals/opens sensitive resume payloads (plan §A9).
pub trait PayloadProtector {
    fn seal(&self, plaintext: &[u8]) -> Result<EncryptedPayload, ProtError>;
    fn open(&self, payload: &EncryptedPayload) -> Result<Vec<u8>, ProtError>;
}

/// Materializes a secret at an exact version/digest (plan §A11).
pub trait SecretMaterializer {
    fn materialize_exact(
        &self,
        secret_ref: &str,
        version: &str,
        expected_digest: &str,
    ) -> Result<SecretMaterial, SecretError>;
}

/// Resolves a `SecretRef` to its pinned version/digest reference (plan §A11). The
/// reference (not the material) is what enters args/trace.
pub trait SecretResolver {
    fn resolve_ref(&self, secret_id: &str) -> Result<serde_json::Value, SecretError>;
}

/// Two-phase node executor (plan §A12). The only async trait besides `Interpreter`.
#[async_trait]
pub trait NodeExecutor {
    async fn prepare(&self, req: &PrepareRequest) -> PrepareResult;
    /// After lock, before start: TOCTOU re-check; `Err(PrepareResult)` → caller
    /// bumps generation + re-prepares.
    async fn revalidate(&self, inv: &PreparedInvocation) -> Result<(), PrepareResult>;
    async fn execute(&self, inv: &PreparedInvocation) -> ExecutionReceipt;
}

/// The interpreter spine (plan §A14). Runs to a quiescent point.
#[async_trait]
pub trait Interpreter {
    async fn start(&self, req: crate::run::RunRequest) -> crate::run::QuiescentRunStatus;
    async fn resume(
        &self,
        run_id: &str,
        ev: crate::run::ExternalEvent,
    ) -> crate::run::QuiescentRunStatus;
    async fn cancel(&self, run_id: &str) -> crate::run::CancelResult;
    async fn status(&self, run_id: &str) -> RunSnapshot;
}

/// Validates graph structure (no cycles/dangling/Semantic-with-side-effect; plus
/// RuntimeFeatures node-kind gate — A2). Sync.
pub trait GraphValidator {
    fn validate_structure(
        &self,
        graph: &ExecGraph,
        features: &RuntimeFeatures,
    ) -> Result<(), GraphError>;
}

/// Validates a candidate graph against current run state (no mutating Done /
/// deleting Committed / reviving Blocked / base mismatch). Sync.
pub trait GraphTransitionValidator {
    fn validate_transition(
        &self,
        current: &RunSnapshot,
        candidate: &ExecGraph,
    ) -> Result<(), TransitionError>;
}

/// Validates authority/budget deltas of a candidate graph (no escalation / no
/// voiding approval receipts). Sync.
pub trait PolicyValidator {
    fn validate_authority_delta(
        &self,
        current: &AuthorityEnvelope,
        candidate: &ExecGraph,
    ) -> Result<(), PolicyError>;
}

// ---------------------------------------------------------------------------
// Misc support types referenced across the protocol
// ---------------------------------------------------------------------------

/// Concurrency limits per node kind (spec §2.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConcurrencyLimits {
    pub semantic: usize,
    pub deterministic: usize,
    pub subagent: usize,
}

/// A scoped recovery-dispatch outcome (plan §A13).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DispatchOutcome {
    Ran(ExecutionReceipt),
    Busy,
    Suspended(HumanRequest),
    PrepareFailed(String),
}

/// A persisted pending-recovery list rebuilt on resume (re-export convenience).
pub type PendingRecoveries = Vec<PendingRecovery>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::canonical_hash;
    use crate::invocation::ToolIdentity;

    #[test]
    fn capability_grant_hash_covers_target_and_evidence() {
        let grant = CapabilityGrant {
            target: ExecutorTarget::Tool(ToolIdentity {
                id: "tool.x".into(),
                version: "1".into(),
            }),
            axes: vec![CapabilityAxis::Read],
            evidence: GrantEvidence {
                system_hash: "s".into(),
                tenant_hash: "t".into(),
                user_hash: "u".into(),
                skill_hash: "k".into(),
                delegation_hash: "d".into(),
                environment_hash: "e".into(),
            },
        };
        let h1 = canonical_hash(&grant).unwrap();
        let mut g2 = grant.clone();
        g2.evidence.tenant_hash = "t2".into();
        assert_ne!(h1, canonical_hash(&g2).unwrap());
        // round-trip
        let text = serde_json::to_string(&grant).unwrap();
        let back: CapabilityGrant = serde_json::from_str(&text).unwrap();
        assert_eq!(grant, back);
    }

    #[test]
    fn resolved_tool_round_trip() {
        let tool = ResolvedTool {
            id: "tool.x".into(),
            version: "1".into(),
            supports_status_query: true,
            supports_rollback: false,
            supports_commit_prepared: false,
            compensation_ref: Some("comp.x".into()),
            sink_classes: vec![SinkClass::Sql, SinkClass::FilePath],
        };
        let text = serde_json::to_string(&tool).unwrap();
        let back: ResolvedTool = serde_json::from_str(&text).unwrap();
        assert_eq!(tool, back);
    }
}
