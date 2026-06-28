//! INT-4 — `SpineService`: the single seam that composes the whole SP-A Spine with
//! the host's REAL backends (plan boundaries B1 + B2).
//!
//! This is the one place all Spine wiring lives. The CLI (INT-5) and the future IPC
//! path (Phase B) both drive a Skill by calling `SpineService` — there is no second
//! execution path, and `main.rs` holds no Spine wiring of its own (B1). This service
//! IS the skill-execution path: a `start_skill` runs the compiled graph through the
//! Spine ONCE; there is no "agent plans, then the Spine re-executes" double loop (B2).
//!
//! ## What it composes
//! `SpineService::new` builds the full `Spine` from INT-1/2/3 + the Phase-6 runtime:
//!   1. the host `ToolRegistry` ([`build_registry`]) + a real [`CompositeExecutor`]
//!      (fs + shell, exactly like `main.rs::build_session`) → [`HostToolHost`] (INT-2);
//!   2. [`HostModelHost::from_config`] (INT-3) over the configured local model;
//!   3. a [`SpineCatalog`] (INT-1) from the registry's `SpineToolMetadata` + the local
//!      model identity;
//!   4. a six-scope [`ResolutionContext`] (INT-1 `build_resolution_context`);
//!   5. a [`DefaultNodeExecutor`] over those hosts + the catalog + the dev secret/
//!      policy placeholders;
//!   6. a file- (or in-memory) backed [`SqliteRunStore`];
//!   7. an [`ApprovalAuthority`];
//!   8. a v1 [`RuntimeFeatures`] = {Deterministic, Semantic} (SubAgent rejected);
//!   9. `Spine::new(...)` composing all of the above, with every registered
//!      `SkillProgram` registered on it.
//!
//! ## ResolutionContext threading (deviation from the task sketch)
//! The sketch asked whether the `ResolutionContext` is consumed per-call or at
//! construction. It is a CONSTRUCTION field of `DefaultNodeExecutor` (`resolution_ctx`),
//! and `Spine` owns exactly one executor — so the context is fixed for the lifetime of
//! the service, NOT rebuilt per `start_skill`. To keep the skill-authority scope REAL
//! (B3) without a per-skill executor, the service builds ONE context whose `skill`
//! scope is the UNION of every registered skill's declared tools (each step's
//! `capability_ref`). A tool no registered skill declares is therefore genuinely absent
//! from the skill scope and fails closed at resolution. (A stricter per-skill scope
//! would require one executor — hence one `Spine` — per skill; that is a Phase-B
//! refinement once the IPC path needs dynamic skill registration. Documented here so
//! the relaxation is explicit, not accidental.)
//!
//! ## v1 dev placeholders (documented; the real sources come later)
//! - **Store payload protector**: [`LocalKeyProtector::dev`] — a fixed dev key. The
//!   real key comes from the host's key management (Phase B / A9 protector seam).
//! - **Approval authority key**: a fixed dev MAC key + key id. The real key comes from
//!   the trusted-UI approval key store (A5); rotation is via `key_id`.
//! - **Party policies**: all-`Allow` ([`PartyPolicies`] system/tenant/user/tool/
//!   environment) — so only a node's own approval floor / Irreversible side-effect /
//!   taint can trigger `RequireApproval` in v1. Real multi-party stances arrive with
//!   the tenant/user policy sources later (A4).
//! - **Secret resolver/materializer**: [`NullSecretResolver`]/[`NullSecretMaterializer`]
//!   — the host's sample fs/shell tools carry no secrets, so these never materialize
//!   anything; a real secret store replaces them when a tool needs credentials (A11).

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::Duration;

use agent_runtime::config::Config;
use agent_runtime::{CompositeExecutor, ShellExecutor, ToolSpec, WorkspaceExecutor};
use interpreter_protocol::approval::SinkClass;
use interpreter_protocol::budget::BudgetLedger;
use interpreter_protocol::program::SkillProgram;
use interpreter_protocol::run::{
    ExternalEvent, QuiescentRunStatus, RunRequest, RunSnapshot, RuntimeFeatures,
};
use interpreter_protocol::traits::{
    Interpreter, ResolvedModel, RunStore, SecretError, SecretMaterial, SecretMaterializer,
    SecretResolver,
};
use interpreter_protocol::trace::TraceEvent;

use interpreter_runtime::approval::ApprovalAuthority;
use interpreter_runtime::compiler::DefaultSkillCompiler;
use interpreter_runtime::evaluator::DefaultEvaluator;
use interpreter_runtime::executor::{DefaultNodeExecutor, ModelHost};
use interpreter_runtime::interpreter::Spine;
use interpreter_runtime::locks::LockTable;
use interpreter_runtime::policy::{PartyPolicies, PartyPolicy};
use interpreter_runtime::store::{LocalKeyProtector, SqliteRunStore};
use interpreter_runtime::validate::StructureValidator;

use crate::registry::build_registry;
use crate::spine::catalog::{build_resolution_context, SpineCatalog};
use crate::spine::model_host::HostModelHost;
use crate::spine::tool_host::HostToolHost;
use crate::spine::HOST_EPOCHS;

/// The concrete tool-host type the service composes (the host's real
/// `CompositeExecutor` behind the INT-2 adapter).
type ServiceToolHost = HostToolHost<CompositeExecutor>;

/// The dev MAC key id for the placeholder approval authority (rotation selector).
const DEV_APPROVAL_KEY_ID: &str = "dev-approval-key-v1";

/// The dev MAC key for the placeholder approval authority. v1 PLACEHOLDER — the real
/// key comes from the trusted-UI approval key store (A5).
const DEV_APPROVAL_KEY: [u8; 32] = [0x5b; 32];

/// The default Step budget seeded per run (bounds the drive loop). A small fixed v1
/// value; a real per-skill/per-tenant budget arrives with the policy sources (A8).
const DEFAULT_STEP_BUDGET: u32 = 64;

/// Shell command timeout for the host executor — mirrors `main.rs::build_session`.
const SHELL_TIMEOUT: Duration = Duration::from_secs(30);

/// Errors building the service (construction does NO model I/O — see B10/INT-3).
#[derive(Debug)]
pub enum ServiceError {
    /// The host model host could not be built from the config (e.g. cloud default).
    ModelHost(String),
    /// The workspace executor could not be rooted at the configured workspace.
    Executor(String),
    /// The run store could not be opened at the given path.
    Store(String),
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServiceError::ModelHost(detail) => write!(f, "model host: {detail}"),
            ServiceError::Executor(detail) => write!(f, "tool executor: {detail}"),
            ServiceError::Store(detail) => write!(f, "run store: {detail}"),
        }
    }
}

impl std::error::Error for ServiceError {}

/// The single Spine seam shared by the CLI (INT-5) and the future IPC path (B1/B2).
///
/// Holds the composed [`Spine`] over the REAL host backends plus the available skill
/// registry. `start_skill`/`resume` drive the Spine; `status`/`trace` are read-only.
pub struct SpineService {
    /// The composed Spine over the host's real tool + model backends. This is the ONE
    /// execution path (B2).
    interpreter: Spine<ServiceToolHost, HostModelHost>,
    /// The available skills, keyed by `skill_id`. `start_skill` looks a program up
    /// here and (re)registers it on the Spine before starting.
    skills: HashMap<String, SkillProgram>,
}

impl SpineService {
    /// Compose the service from the host config, a run-store path, and the available
    /// skills. Does NO model I/O (the model health is checked at run time, not build
    /// time — INT-3/B10), so this succeeds even with the local model offline.
    ///
    /// `store_path` is a filesystem path for the SQLite run store. Pass `":memory:"`
    /// for an ephemeral in-memory store (tests).
    pub fn new(
        config: &Config,
        store_path: &Path,
        skills: HashMap<String, SkillProgram>,
    ) -> Result<Self, ServiceError> {
        let root = config.workspace.root.clone();

        // (1) Host tool registry + real CompositeExecutor (fs + shell), exactly like
        // main.rs::build_session — then wrap it in the INT-2 HostToolHost.
        let registry = build_registry(&root);
        let specs: Vec<ToolSpec> = registry.iter().cloned().collect();
        let composite = CompositeExecutor::new()
            .route(
                "fs",
                WorkspaceExecutor::new(&root)
                    .map_err(|err| ServiceError::Executor(format!("{err}")))?,
            )
            .route("shell", ShellExecutor::new(&root, SHELL_TIMEOUT));
        let tool_host = HostToolHost::new(composite, &specs, HOST_EPOCHS);

        // (2) Host model host (INT-3) — real local-model identity from config; no I/O.
        let model_host =
            HostModelHost::from_config(config).map_err(ServiceError::ModelHost)?;

        // (3) Catalog (INT-1) from the registry metadata + the local model identity.
        let local_model = resolved_model_from(&model_host);
        let local_model_ids = vec![local_model.model.clone()];
        let catalog = SpineCatalog::new(&specs, vec![local_model]);

        // (4) Six-scope ResolutionContext (INT-1). The skill scope = the UNION of all
        // registered skills' declared tools (see the module doc for why this is built
        // once at construction rather than per `start_skill`).
        let system_tools: Vec<String> =
            specs.iter().map(|spec| spec.function_name.clone()).collect();
        let skill_tools = union_declared_tools(&skills);
        let resolution_ctx = build_resolution_context(
            &system_tools,
            // user scope: documented default = system_tools (no allowed_tools field
            // on Config yet — INT-1 catalog doc).
            &system_tools,
            &skill_tools,
            // environment scope: tools available now = the live registry (v1).
            &system_tools,
            &local_model_ids,
            // skill model scope unspecified ⇒ all-local.
            None,
        );

        // (5) DefaultNodeExecutor over the real hosts + catalog + dev placeholders.
        let executor = DefaultNodeExecutor::new(
            tool_host,
            model_host,
            trusted_host_provenance(),
            Box::new(NullSecretResolver),
            Box::new(NullSecretMaterializer),
            Box::new(catalog),
            // v1 PLACEHOLDER: all-Allow party policies (real multi-party stances — A4).
            all_allow_party_policies(),
            resolution_ctx,
            chrono::Utc::now,
        );

        // (6) Run store. v1 PLACEHOLDER protector: LocalKeyProtector::dev (real key —
        // host key management / A9 protector seam).
        let store = open_store(store_path)?;

        // (7) Approval authority. v1 PLACEHOLDER key (real key — trusted-UI store / A5).
        let authority = ApprovalAuthority::new(DEV_APPROVAL_KEY_ID, DEV_APPROVAL_KEY);

        // (8) v1 RuntimeFeatures: {Deterministic, Semantic} (SubAgent rejected at
        // structure validation, per SP-A scope).
        let features = v1_runtime_features();

        // (9) Compose the Spine and register every available skill on it.
        let interpreter = Spine::new(
            DefaultSkillCompiler::default(),
            StructureValidator,
            store,
            executor,
            DefaultEvaluator::new(),
            authority,
            features,
            LockTable::new(),
            BudgetLedger {
                step: DEFAULT_STEP_BUDGET,
                retrieval: DEFAULT_STEP_BUDGET,
                retry: DEFAULT_STEP_BUDGET,
                replan: DEFAULT_STEP_BUDGET,
            },
        );
        for program in skills.values() {
            interpreter.register_program(program.clone());
        }

        Ok(Self {
            interpreter,
            skills,
        })
    }

    /// Start a run of `skill_id` with `task_spec`. Generates a fresh run id and drives
    /// the Spine to its next quiescent point. An unknown skill id returns
    /// `QuiescentRunStatus::Failed(...)` (no panic) — the Spine itself also fails
    /// closed, but we check here to give a clean caller-facing error.
    ///
    /// `task_spec` is the run's task inputs (a JSON object the skill's bindings read).
    pub async fn start_skill(
        &self,
        skill_id: &str,
        task_spec: serde_json::Value,
    ) -> QuiescentRunStatus {
        if !self.skills.contains_key(skill_id) {
            return QuiescentRunStatus::Failed(
                interpreter_protocol::budget::Termination::Unrecoverable(format!(
                    "unknown skill: {skill_id}"
                )),
            );
        }
        let run_id = self.fresh_run_id(skill_id, &task_spec);
        self.interpreter
            .start(RunRequest {
                run_id,
                skill_id: skill_id.to_string(),
                task_spec,
            })
            .await
    }

    /// Resume a suspended run (an approval response and/or human decision). Delegates
    /// to `Spine::resume` (rebuilds context purely from the persisted snapshot — never
    /// recompiles). An unknown run id returns `Failed` (no panic), matching the Spine.
    pub async fn resume(&self, run_id: &str, event: ExternalEvent) -> QuiescentRunStatus {
        self.interpreter.resume(run_id, event).await
    }

    /// Read-only snapshot of a run (node states + budget + suspensions + pending
    /// recoveries). No advancement. Unknown run ⇒ an empty snapshot (the Spine's
    /// `status` already returns a default snapshot for a missing run).
    pub async fn status(&self, run_id: &str) -> RunSnapshot {
        self.interpreter.status(run_id).await
    }

    /// Read-only ordered trace for a run (for the CLI `trace` command). Returns the
    /// full `commit_seq`-ordered event log; an unknown run yields an empty Vec.
    pub fn trace(&self, run_id: &str) -> Vec<TraceEvent> {
        self.interpreter
            .store()
            .read_trace(run_id)
            .unwrap_or_default()
    }

    /// The available skill ids (for the CLI `list` command / diagnostics).
    pub fn skill_ids(&self) -> impl Iterator<Item = &str> {
        self.skills.keys().map(String::as_str)
    }

    /// Sign an `Approved` receipt for ALL pending `HumanRequest::Approval` entries of
    /// `run_id`, returning an `ExternalEvent` carrying the FIRST signed receipt.
    ///
    /// This is the legitimate single-machine "human-at-the-CLI approves" path (B6).
    /// The flow:
    ///   1. Read the run's `suspensions` from the snapshot to find the suspended node.
    ///   2. Load the persisted `PreparedInvocation` for that node.
    ///   3. Extract its `approval_subject` (set by the executor at prepare-time).
    ///   4. Sign `ApprovalDecision::Approved` using the service's own `ApprovalAuthority`.
    ///   5. Return an `ExternalEvent { approval: Some(receipt), .. }`.
    ///
    /// Only the FIRST suspension is handled per call — call `resume` after each
    /// `approve_pending` to advance the run, then call again if still `WaitingForHuman`.
    ///
    /// Returns `Err` if the run has no pending approval, if the subject is missing from
    /// the persisted prepared invocation, or if signing fails (canonicalization error).
    pub fn approve_pending(&self, run_id: &str) -> Result<ExternalEvent, String> {
        // (1) Snapshot → suspended node ids.
        let store = self.interpreter.store();
        let snapshot = store
            .snapshot(run_id)
            .map_err(|e| format!("cannot read snapshot for {run_id}: {e:?}"))?;

        let node_id = snapshot
            .suspensions
            .first()
            .cloned()
            .ok_or_else(|| format!("run {run_id} has no pending suspensions"))?;

        // (2) Load the persisted PreparedInvocation for the suspended node.
        let prepared = store
            .load_prepared(run_id, &node_id)
            .map_err(|e| format!("cannot load prepared for ({run_id}, {node_id}): {e:?}"))?
            .ok_or_else(|| {
                format!("no persisted prepared invocation found for ({run_id}, {node_id})")
            })?;

        // (3) Extract the ApprovalSubject — the executor stamps this at prepare time.
        let subject = prepared.approval_subject.ok_or_else(|| {
            format!(
                "prepared invocation for ({run_id}, {node_id}) carries no approval_subject — \
                 the node may not require approval"
            )
        })?;

        // (4) Sign Approved over the exact subject using the host's authority.
        // The ApprovalAuthority is private to the Spine; we re-build one with the SAME
        // dev key/id (v1 placeholder — matches the authority the Spine uses at gate
        // time, so `gate_admits` will verify successfully).
        let authority = ApprovalAuthority::new(DEV_APPROVAL_KEY_ID, DEV_APPROVAL_KEY);
        let receipt = authority
            .sign(
                subject,
                interpreter_protocol::approval::ApprovalDecision::Approved,
                "cli-human",
            )
            .map_err(|e| format!("approval signing failed: {e:?}"))?;

        // (5) Wrap in ExternalEvent.
        Ok(ExternalEvent {
            approval: Some(receipt),
            human_decision: None,
        })
    }

    /// Start a skill run with an explicit run id (for the CLI interpret command,
    /// which prints the run id so the user can `resume`/`status`/`trace` it later).
    pub async fn start_skill_with_id(
        &self,
        run_id: &str,
        skill_id: &str,
        task_spec: serde_json::Value,
    ) -> QuiescentRunStatus {
        if !self.skills.contains_key(skill_id) {
            return QuiescentRunStatus::Failed(
                interpreter_protocol::budget::Termination::Unrecoverable(format!(
                    "unknown skill: {skill_id}"
                )),
            );
        }
        self.interpreter
            .start(RunRequest {
                run_id: run_id.to_string(),
                skill_id: skill_id.to_string(),
                task_spec,
            })
            .await
    }

    /// Generate a fresh, deterministic-ish run id from `(skill_id, task, now)`. The
    /// timestamp guarantees uniqueness across repeated starts of the same skill+task
    /// (so an idempotent restart only happens on an explicit re-`start` of the SAME
    /// run id, never accidentally).
    fn fresh_run_id(&self, skill_id: &str, task_spec: &serde_json::Value) -> String {
        let now = chrono::Utc::now();
        let seed = serde_json::json!({
            "skill_id": skill_id,
            "task": task_spec,
            "ts_nanos": now.timestamp_nanos_opt().unwrap_or_else(|| now.timestamp_millis()),
        });
        // canonical_hash gives a stable 64-hex id; fall back to a timestamp-tagged id
        // if the task spec somehow isn't canonicalizable (e.g. a JSON float).
        match interpreter_protocol::hash::canonical_hash(&seed) {
            Ok(hash) => format!("run-{}-{}", sanitize(skill_id), &hash[..16]),
            Err(_) => format!("run-{}-{}", sanitize(skill_id), now.timestamp_nanos_opt().unwrap_or_default()),
        }
    }
}

/// The union of every registered skill's declared tools (each step's `capability_ref`).
/// This is the `skill` authorization scope basis (see the module doc).
fn union_declared_tools(skills: &HashMap<String, SkillProgram>) -> Vec<String> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    for program in skills.values() {
        for step in &program.steps {
            if let Some(tool_id) = &step.capability_ref {
                set.insert(tool_id.clone());
            }
        }
    }
    set.into_iter().collect()
}

/// Build the local model's `ResolvedModel` (sink class = StructuredData) from the host
/// model host's real identity (INT-3 B8). The catalog keys models by their `model` id.
fn resolved_model_from(model_host: &HostModelHost) -> ResolvedModel {
    use interpreter_protocol::invocation::ExecutorIdentity;
    match model_host.identity() {
        ExecutorIdentity::Model {
            provider,
            model,
            config_hash,
        } => ResolvedModel {
            provider,
            model,
            config_hash,
            sink_classes: vec![SinkClass::StructuredData],
        },
        // The host model host always reports a Model identity (INT-3); a non-Model
        // identity is impossible, but fail closed to a placeholder rather than panic.
        other => ResolvedModel {
            provider: "local".into(),
            model: format!("{other:?}"),
            config_hash: String::new(),
            sink_classes: vec![SinkClass::StructuredData],
        },
    }
}

/// v1 RuntimeFeatures: {Deterministic, Semantic} — SubAgent rejected at validation.
fn v1_runtime_features() -> RuntimeFeatures {
    use interpreter_protocol::graph::NodeKind;
    let mut kinds = BTreeSet::new();
    kinds.insert(NodeKind::Deterministic);
    kinds.insert(NodeKind::Semantic);
    RuntimeFeatures {
        supported_node_kinds: kinds,
    }
}

/// All-`Allow` party policies. v1 PLACEHOLDER — only a node's own approval floor /
/// Irreversible side-effect / taint can trigger `RequireApproval` until the real
/// tenant/user policy sources arrive (A4).
fn all_allow_party_policies() -> PartyPolicies {
    PartyPolicies {
        system: PartyPolicy::allow(),
        tenant: PartyPolicy::allow(),
        user: PartyPolicy::allow(),
        tool: PartyPolicy::allow(),
        environment: PartyPolicy::allow(),
    }
}

/// The host program provenance: the host's own compiled skills are trusted
/// (`SignedTrusted` + `Trusted`), so their `Constant`/`default` values are
/// `Trusted+SkillSupplied` (A7). Third-party marketplace skills would carry a
/// different (untrusted) provenance — out of scope for the v1 host.
fn trusted_host_provenance() -> interpreter_protocol::program::ProgramProvenance {
    use interpreter_protocol::data::TrustLevel;
    use interpreter_protocol::program::{ProgramProvenance, SignatureStatus};
    ProgramProvenance {
        publisher_id: "agent-host".into(),
        signature_status: SignatureStatus::SignedTrusted,
        trust: TrustLevel::Trusted,
        checksum: "host".into(),
    }
}

/// Open the run store at `store_path` (`:memory:` ⇒ in-memory). Both use the v1
/// PLACEHOLDER [`LocalKeyProtector::dev`] payload protector.
fn open_store(store_path: &Path) -> Result<SqliteRunStore<LocalKeyProtector>, ServiceError> {
    let path_str = store_path.to_string_lossy();
    let store = if path_str == ":memory:" {
        SqliteRunStore::open_in_memory(LocalKeyProtector::dev())
    } else {
        SqliteRunStore::open(&path_str, LocalKeyProtector::dev())
    };
    store.map_err(|err| ServiceError::Store(format!("{err:?}")))
}

/// Sanitize a skill id for use inside a run id (keep it human-readable but safe).
fn sanitize(skill_id: &str) -> String {
    skill_id
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect()
}

// ---------------------------------------------------------------------------
// Null secret seams (the host's sample fs/shell tools carry no secrets — A11)
// ---------------------------------------------------------------------------

/// A secret resolver for the v1 host: the sample fs/shell tools declare no secret
/// inputs, so this is never asked to resolve one. If a skill ever references a
/// `SecretRef`, this fails closed (`NotFound`) until a real secret store is wired (A11).
struct NullSecretResolver;
impl SecretResolver for NullSecretResolver {
    fn resolve_ref(&self, secret_id: &str) -> Result<serde_json::Value, SecretError> {
        Err(SecretError::NotFound(format!(
            "no secret store configured for {secret_id:?} (v1 host has no secrets)"
        )))
    }
}

/// A secret materializer for the v1 host: never invoked because no tool carries a
/// secret. Fails closed if reached. The real materializer arrives with the secret
/// store (A11).
struct NullSecretMaterializer;
impl SecretMaterializer for NullSecretMaterializer {
    fn materialize_exact(
        &self,
        secret_ref: &str,
        _version: &str,
        _expected_digest: &str,
    ) -> Result<SecretMaterial, SecretError> {
        Err(SecretError::NotFound(format!(
            "no secret store configured for {secret_ref:?} (v1 host has no secrets)"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration as StdDuration;

    use agent_contracts::CapabilityAxis;
    use interpreter_protocol::data::TrustLevel;
    use interpreter_protocol::graph::{
        InputBinding, InputSource, NodeCriticality, NodeKind, SideEffectClass,
    };
    use interpreter_protocol::program::{ProgramProvenance, SignatureStatus, SkillStep};
    use interpreter_protocol::trace::TraceEvent;

    // A config whose default points at a local provider on a closed port: the model
    // host BUILDS (no I/O at construction) but a Semantic node would fail at run time.
    // Our end-to-end test uses a Deterministic-only skill, so the model is never hit.
    const LOCAL_CONFIG: &str = r#"
[workspace]
root = "WORKSPACE_ROOT"
[model]
default = "qwen-local"
[[model.providers]]
id = "qwen-local"
kind = "local"
endpoint = "http://127.0.0.1:1"
model = "qwen/qwen3-test"
"#;

    fn config_for(workspace: &Path) -> Config {
        // TOML needs forward slashes / escaped backslashes; use a JSON-string escape
        // of the path so Windows backslashes survive the TOML parse.
        let root = workspace.to_string_lossy().replace('\\', "\\\\");
        let toml = LOCAL_CONFIG.replace("WORKSPACE_ROOT", &root);
        Config::from_toml(&toml).expect("sample config parses")
    }

    /// A Deterministic node binding a trusted `Constant` value into a tool param. The
    /// host tool `read_file` reads `path` — so this runs WITHOUT the model. A trusted
    /// Constant (the program is `SignedTrusted`) avoids the taint gate that a tainted
    /// Task input → `FilePath` sink would otherwise trigger (RequireApproval), keeping
    /// this end-to-end path a clean Allow → Completed.
    fn det_step(id: &str, tool: &str, constant: serde_json::Value, as_param: &str) -> SkillStep {
        SkillStep {
            id: id.into(),
            kind: NodeKind::Deterministic,
            capability_ref: Some(tool.into()),
            capability: vec![CapabilityAxis::Read],
            inputs: vec![InputBinding {
                source: InputSource::Constant { value: constant },
                as_param: as_param.into(),
                required: true,
                default: None,
            }],
            output_schema: serde_json::json!({"type": "object"}),
            side_effect: SideEffectClass::ReadOnly,
            resource_claims: vec![],
            timeout: StdDuration::from_secs(30),
            criticality: NodeCriticality::Required,
            requires_approval: None,
            preconditions: vec![],
            postconditions: vec![],
            evaluator_ref: None,
        }
    }

    fn program(skill_id: &str, steps: Vec<SkillStep>) -> SkillProgram {
        SkillProgram {
            skill_id: skill_id.into(),
            skill_version: "1.0.0".into(),
            program_checksum: "test".into(),
            provenance: ProgramProvenance {
                publisher_id: "agent-host".into(),
                signature_status: SignatureStatus::SignedTrusted,
                trust: TrustLevel::Trusted,
                checksum: "test".into(),
            },
            steps,
        }
    }

    fn skills_with(programs: Vec<SkillProgram>) -> HashMap<String, SkillProgram> {
        programs
            .into_iter()
            .map(|p| (p.skill_id.clone(), p))
            .collect()
    }

    /// A unique temp dir as the workspace + a temp file as the store path.
    fn temp_workspace(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut dir = std::env::temp_dir();
        dir.push(format!("sp_int4_{tag}_{nanos}_{n}"));
        std::fs::create_dir_all(&dir).expect("create temp workspace");
        dir
    }

    // ===================================================================
    // new() builds with NO model I/O (model offline / closed port is fine).
    // ===================================================================

    #[test]
    fn new_builds_without_touching_the_model() {
        let ws = temp_workspace("build");
        let config = config_for(&ws);
        let skills = skills_with(vec![program(
            "skill.read",
            vec![det_step("a", "read_file", serde_json::json!("any.txt"), "path")],
        )]);
        let store_path = ws.join("runs.sqlite");
        let service = SpineService::new(&config, &store_path, skills);
        assert!(
            service.is_ok(),
            "service builds without the model running: {:?}",
            service.err()
        );
    }

    // ===================================================================
    // Unknown skill id ⇒ Failed (no panic).
    // ===================================================================

    #[tokio::test]
    async fn unknown_skill_id_fails_without_panicking() {
        let ws = temp_workspace("unknown");
        let config = config_for(&ws);
        let service = SpineService::new(
            &config,
            &ws.join("runs.sqlite"),
            skills_with(vec![program(
                "skill.read",
                vec![det_step("a", "read_file", serde_json::json!("any.txt"), "path")],
            )]),
        )
        .expect("service builds");

        let status = service
            .start_skill("skill.does.not.exist", serde_json::json!({}))
            .await;
        match status {
            QuiescentRunStatus::Failed(_) => {}
            other => panic!("expected Failed for unknown skill, got {other:?}"),
        }
    }

    // ===================================================================
    // End-to-end: a Deterministic-only skill runs on the REAL HostToolHost +
    // fs executor + store, reaching Completed WITHOUT needing the model.
    // ===================================================================

    #[tokio::test]
    async fn deterministic_skill_runs_end_to_end_without_the_model() {
        let ws = temp_workspace("e2e");
        // A known file the read_file tool will read.
        let file_rel = "hello.txt";
        std::fs::write(ws.join(file_rel), "spine integration").expect("write workspace file");

        let config = config_for(&ws);
        let store_path = ws.join("runs.sqlite");
        // The path is a trusted Constant (avoids the taint gate); the file lives in
        // the temp workspace so the real WorkspaceExecutor reads it successfully.
        let service = SpineService::new(
            &config,
            &store_path,
            skills_with(vec![program(
                "skill.read",
                vec![det_step(
                    "read_node",
                    "read_file",
                    serde_json::json!(file_rel),
                    "path",
                )],
            )]),
        )
        .expect("service builds");

        // (a) The public start_skill path reaches the expected terminal status using
        // the REAL HostToolHost + fs executor + store, WITHOUT touching the model.
        let status = service
            .start_skill("skill.read", serde_json::json!({}))
            .await;
        assert_eq!(
            status,
            QuiescentRunStatus::Completed,
            "a Deterministic read_file skill completes on the real fs tool + store, no model"
        );

        // (b) status()/trace() read back the recorded run. start_skill mints an
        // internal run id we don't hold, so for the store-readback assertions we drive
        // ONE run through the Spine with a KNOWN id (same real backends) and inspect it.
        let run_id = "run-known-e2e".to_string();
        let known = RunRequest {
            run_id: run_id.clone(),
            skill_id: "skill.read".into(),
            task_spec: serde_json::json!({}),
        };
        let known_status = service.interpreter.start(known).await;
        assert_eq!(known_status, QuiescentRunStatus::Completed);

        // status() reads back the recorded node state (Done) for the known run.
        let snapshot = service.status(&run_id).await;
        assert_eq!(snapshot.run_id, run_id);
        assert_eq!(
            snapshot.node_states.get("read_node"),
            Some(&interpreter_protocol::graph::NodeState::Done),
            "the node is recorded Done in the store"
        );

        // trace() reads back a non-empty, finished trace for the known run.
        let trace = service.trace(&run_id);
        assert!(!trace.is_empty(), "the run's trace is recorded");
        let finished = trace
            .iter()
            .filter(|ev| matches!(ev, TraceEvent::InvocationFinished(_)))
            .count();
        assert!(
            finished >= 1,
            "the deterministic invocation left a finished receipt in the store"
        );
    }
}
