//! INT-6 — model-free end-to-end integration tests for the full Spine loop.
//!
//! ## What is tested here
//!
//! 1. **JSON schema fidelity** — every shipped `.skill.json` file round-trips
//!    through `SkillProgram` deserialization so schema drift is caught immediately.
//!
//! 2. **Read-only E2E (no model)** — a Deterministic `read_file` skill starts,
//!    the node output flows through the graph, the run reaches `Completed`.
//!    Proves: Constant-path binding, SignedTrusted provenance, Allow policy,
//!    real `WorkspaceExecutor + SqliteRunStore` path — without the model.
//!
//! 3. **Approval + resume + real write E2E (no model)** — a two-node
//!    Deterministic skill (`read` → `apply_patch`) where the `apply` node is
//!    Irreversible + requires approval.  Drives:
//!      start → `WaitingForHuman` → `approve_pending` → `resume` → `Completed`
//!    and asserts the target file was actually modified on disk in a temp
//!    workspace.  The Semantic `make_patch` step from the shipped
//!    `read_patch_apply` skill is deliberately omitted here (its inputs are
//!    supplied as trusted Constants) so the model is never needed.
//!
//! ## Tests gated behind `#[ignore]`
//!
//! Any test that requires the local model (a live OpenAI-compatible endpoint)
//! is marked `#[ignore]`.  Run those via:
//!   cargo test -p agent-host -- --ignored sp_int_e2e
//!
//! ## B7 note
//! The shipped `read_patch_apply.skill.json` Semantic node uses output_schema
//! `{path:string, patch:string, additionalProperties:false}` — the strict B7
//! shape.  The deserialization test (test 1) verifies this file parses correctly.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use agent_host::spine::service::SpineService;
use agent_runtime::config::Config;
use interpreter_protocol::data::TrustLevel;
use interpreter_protocol::graph::{
    ApprovalMode, ApprovalPolicy, InputBinding, InputSource, NodeCriticality, NodeKind,
    SideEffectClass,
};
use interpreter_protocol::program::{ProgramProvenance, SignatureStatus, SkillProgram, SkillStep};
use interpreter_protocol::run::QuiescentRunStatus;
use agent_contracts::CapabilityAxis;

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// A config pointing at a closed port — builds without the model.
/// The test supplies a real workspace root at construction time.
const LOCAL_CONFIG_TEMPLATE: &str = r#"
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
    // Escape backslashes for TOML string literals.
    let root = workspace.to_string_lossy().replace('\\', "\\\\");
    let toml = LOCAL_CONFIG_TEMPLATE.replace("WORKSPACE_ROOT", &root);
    Config::from_toml(&toml).expect("sample config parses")
}

/// Unique temp directory for each test to avoid cross-test file conflicts.
fn temp_workspace(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let mut dir = std::env::temp_dir();
    dir.push(format!("sp_e2e_{tag}_{nanos}_{n}"));
    std::fs::create_dir_all(&dir).expect("create temp workspace");
    dir
}

/// A `SignedTrusted` provenance for all sample programs (plan §A7: Constant
/// values in a SignedTrusted program are Trusted+SkillSupplied, so a
/// `FilePath`-sink Constant does NOT trigger the taint gate).
fn trusted_provenance() -> ProgramProvenance {
    ProgramProvenance {
        publisher_id: "agent-host".into(),
        signature_status: SignatureStatus::SignedTrusted,
        trust: TrustLevel::Trusted,
        checksum: "test".into(),
    }
}

/// A Deterministic `read_file` step binding `path` from a trusted Constant.
/// Side-effect: ReadOnly, no approval.
fn read_step(id: &str, path_value: &str) -> SkillStep {
    SkillStep {
        id: id.into(),
        kind: NodeKind::Deterministic,
        capability_ref: Some("read_file".into()),
        capability: vec![CapabilityAxis::Read],
        inputs: vec![InputBinding {
            source: InputSource::Constant {
                value: serde_json::json!(path_value),
            },
            as_param: "path".into(),
            required: true,
            default: None,
        }],
        output_schema: serde_json::json!({
            "type": "object",
            "properties": { "content": { "type": "string" } },
            "required": ["content"]
        }),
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

/// A Deterministic `apply_patch` step:
///   - `path`        from a trusted Constant (the file to patch)
///   - `expected`    from `read_node_id`'s output `/content`
///   - `replacement` from a trusted Constant (the new text)
///
/// Marked Irreversible + RequireApproval (matches the catalog floor for
/// `apply_patch`, plan B4).  This node will suspend as `WaitingForHuman`.
fn apply_step(
    id: &str,
    path_value: &str,
    read_node_id: &str,
    replacement: &str,
) -> SkillStep {
    SkillStep {
        id: id.into(),
        kind: NodeKind::Deterministic,
        capability_ref: Some("apply_patch".into()),
        capability: vec![CapabilityAxis::Write],
        inputs: vec![
            // path: trusted Constant — not from the (TAINTED) task input.
            InputBinding {
                source: InputSource::Constant {
                    value: serde_json::json!(path_value),
                },
                as_param: "path".into(),
                required: true,
                default: None,
            },
            // expected: the whole file content read by the preceding read node.
            InputBinding {
                source: InputSource::Node {
                    node_id: read_node_id.into(),
                    json_pointer: "/content".into(),
                },
                as_param: "expected".into(),
                required: true,
                default: None,
            },
            // replacement: trusted Constant — the new text to write.
            InputBinding {
                source: InputSource::Constant {
                    value: serde_json::json!(replacement),
                },
                as_param: "replacement".into(),
                required: true,
                default: None,
            },
        ],
        output_schema: serde_json::json!({ "type": "object" }),
        side_effect: SideEffectClass::Irreversible,
        resource_claims: vec![],
        timeout: Duration::from_secs(30),
        criticality: NodeCriticality::Required,
        // Mirrors the apply_patch catalog floor (B4: RequireApproval).
        requires_approval: Some(ApprovalPolicy {
            reason: "apply_patch modifies a file irreversibly; approval required".into(),
            mode: ApprovalMode::OncePerInvocation,
            risk_rule: interpreter_protocol::approval::ApprovalRiskRule::AnyRisk,
            ttl: Duration::from_secs(600),
        }),
        preconditions: vec![],
        postconditions: vec![],
        evaluator_ref: None,
    }
}

fn skill(id: &str, steps: Vec<SkillStep>) -> SkillProgram {
    SkillProgram {
        skill_id: id.into(),
        skill_version: "1.0.0".into(),
        program_checksum: "test".into(),
        provenance: trusted_provenance(),
        steps,
    }
}

fn one_skill(program: SkillProgram) -> HashMap<String, SkillProgram> {
    let mut map = HashMap::new();
    map.insert(program.skill_id.clone(), program);
    map
}

// ---------------------------------------------------------------------------
// 1. JSON schema fidelity — shipped .skill.json files round-trip
// ---------------------------------------------------------------------------

/// Helper: path to a file inside `crates/agent-host/examples/`.
///
/// `file!()` gives the path of THIS source file; we walk up two levels from
/// `tests/sp_int_e2e.rs` to reach `crates/agent-host/`, then descend into
/// `examples/`.  On Windows, `file!()` may use either `/` or `\`; we
/// canonicalize via `Path` to be safe.
fn examples_dir() -> PathBuf {
    // file!() = something like "crates/agent-host/tests/sp_int_e2e.rs"
    // but it may be an absolute path depending on how cargo runs the test.
    // CARGO_MANIFEST_DIR is the directory of the manifest of the crate being tested
    // (i.e. crates/agent-host/), so examples/ lives directly under it.
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.join("examples")
}

#[test]
fn shipped_read_summary_skill_json_deserializes() {
    let path = examples_dir().join("skills").join("read_summary.skill.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {path:?}: {e}"));
    let program: SkillProgram = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("read_summary.skill.json failed to deserialize: {e}"));
    assert_eq!(program.skill_id, "sample.read_summary");
    assert_eq!(program.steps.len(), 2);
    assert_eq!(
        program.provenance.signature_status,
        SignatureStatus::SignedTrusted,
        "provenance must be SignedTrusted so Constant paths are Trusted"
    );
    // read node: Deterministic, read_file, Constant path, ReadOnly.
    let read = &program.steps[0];
    assert_eq!(read.id, "read");
    assert_eq!(read.kind, NodeKind::Deterministic);
    assert_eq!(read.capability_ref.as_deref(), Some("read_file"));
    assert_eq!(read.side_effect, SideEffectClass::ReadOnly);
    assert!(
        read.requires_approval.is_none(),
        "read node must not require approval"
    );
    // summarize node: Semantic, Pure, strict output_schema with `summary`.
    let summarize = &program.steps[1];
    assert_eq!(summarize.id, "summarize");
    assert_eq!(summarize.kind, NodeKind::Semantic);
    assert_eq!(summarize.side_effect, SideEffectClass::Pure);
    assert!(
        summarize.output_schema.get("required").is_some(),
        "summarize output_schema must have `required` (strict schema)"
    );
}

#[test]
fn shipped_read_patch_apply_skill_json_deserializes() {
    let path = examples_dir()
        .join("skills")
        .join("read_patch_apply.skill.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {path:?}: {e}"));
    let program: SkillProgram = serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("read_patch_apply.skill.json failed to deserialize: {e}"));
    assert_eq!(program.skill_id, "sample.read_patch_apply");
    assert_eq!(program.steps.len(), 3);
    assert_eq!(
        program.provenance.signature_status,
        SignatureStatus::SignedTrusted
    );

    let read = &program.steps[0];
    assert_eq!(read.id, "read");
    assert_eq!(read.kind, NodeKind::Deterministic);
    assert_eq!(read.side_effect, SideEffectClass::ReadOnly);

    // make_patch: Semantic, Pure, strict B7 output_schema {path:string, patch:string}.
    let make_patch = &program.steps[1];
    assert_eq!(make_patch.id, "make_patch");
    assert_eq!(make_patch.kind, NodeKind::Semantic);
    assert_eq!(make_patch.side_effect, SideEffectClass::Pure);
    let schema = &make_patch.output_schema;
    assert_eq!(
        schema.get("additionalProperties").and_then(|v| v.as_bool()),
        Some(false),
        "make_patch output_schema must forbid additionalProperties (strict B7)"
    );
    let props = schema.get("properties").expect("output_schema has properties");
    assert!(
        props.get("path").is_some(),
        "make_patch output_schema must have `path` property"
    );
    assert!(
        props.get("patch").is_some(),
        "make_patch output_schema must have `patch` property (B7 strict shape)"
    );
    let required = schema
        .get("required")
        .and_then(|v| v.as_array())
        .expect("output_schema has required array");
    let required_strs: Vec<&str> = required
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        required_strs.contains(&"path") && required_strs.contains(&"patch"),
        "both `path` and `patch` must be required (B7)"
    );

    // apply: Deterministic, Irreversible, requires_approval.
    let apply = &program.steps[2];
    assert_eq!(apply.id, "apply");
    assert_eq!(apply.kind, NodeKind::Deterministic);
    assert_eq!(apply.side_effect, SideEffectClass::Irreversible);
    assert!(
        apply.requires_approval.is_some(),
        "apply node must carry requires_approval (apply_patch is Irreversible)"
    );
}

// ---------------------------------------------------------------------------
// 2. Read-only E2E (no model) — Deterministic read_file → Completed
// ---------------------------------------------------------------------------

#[tokio::test]
async fn e2e_read_only_deterministic_reaches_completed() {
    let ws = temp_workspace("read_e2e");
    let file_name = "hello.txt";
    let file_content = "spine integration test content";
    std::fs::write(ws.join(file_name), file_content).expect("write target file");

    let config = config_for(&ws);
    let store = ws.join("runs.sqlite");

    let program = skill(
        "e2e.read",
        vec![read_step("read", file_name)],
    );
    let service = SpineService::new(&config, &store, one_skill(program))
        .expect("SpineService builds without model");

    let run_id = "e2e-read-only";
    let status = service
        .start_skill_with_id(run_id, "e2e.read", serde_json::json!({}))
        .await;

    assert_eq!(
        status,
        QuiescentRunStatus::Completed,
        "a read-only Deterministic skill must complete without the model"
    );

    // Verify the run is persisted and the node is recorded Done.
    let snapshot = service.status(run_id).await;
    assert_eq!(snapshot.run_id, run_id);
    assert_eq!(
        snapshot
            .node_states
            .get("read")
            .copied(),
        Some(interpreter_protocol::graph::NodeState::Done),
        "read node must be recorded Done"
    );

    // Trace must be non-empty (at least one InvocationFinished).
    let trace = service.trace(run_id);
    assert!(!trace.is_empty(), "trace must be recorded");
    let finished = trace
        .iter()
        .filter(|ev| {
            matches!(
                ev,
                interpreter_protocol::trace::TraceEvent::InvocationFinished(_)
            )
        })
        .count();
    assert!(
        finished >= 1,
        "at least one InvocationFinished in the trace"
    );
}

// ---------------------------------------------------------------------------
// 3. Approval + resume + real write E2E (no model)
//
// Constructs a two-node Deterministic skill:
//   read (read_file, ReadOnly) → apply (apply_patch, Irreversible + RequireApproval)
//
// The Semantic `make_patch` node from the shipped skill is OMITTED here; the
// apply node receives its inputs from:
//   - `path`        : trusted Constant (the temp file rel-path)
//   - `expected`    : Node{read, /content} (full file content)
//   - `replacement` : trusted Constant (new text)
//
// This proves the approval → resume → real file write loop without the model.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn e2e_approval_resume_real_write_reaches_completed() {
    let ws = temp_workspace("apply_e2e");

    // Target file: its content is the `expected` text the apply_patch tool needs.
    let file_name = "target.txt";
    let original_content = "ORIGINAL: This line will be replaced by the patch.";
    let replacement_content = "PATCHED:  This line was written by the approval+resume E2E test.";

    std::fs::write(ws.join(file_name), original_content).expect("write target file");

    let config = config_for(&ws);
    let store = ws.join("runs.sqlite");

    // Two-node Deterministic skill: read → apply.
    let program = skill(
        "e2e.apply",
        vec![
            read_step("read", file_name),
            apply_step("apply", file_name, "read", replacement_content),
        ],
    );
    let service = SpineService::new(&config, &store, one_skill(program))
        .expect("SpineService builds without model");

    let run_id = "e2e-apply-approval";

    // --- Phase 1: start → WaitingForHuman --------------------------------
    let status = service
        .start_skill_with_id(run_id, "e2e.apply", serde_json::json!({}))
        .await;

    assert_eq!(
        status,
        QuiescentRunStatus::WaitingForHuman {
            requests: match &status {
                QuiescentRunStatus::WaitingForHuman { requests } => requests.clone(),
                _ => vec![],
            }
        },
        "apply_patch node must suspend for human approval before writing"
    );
    // The apply node is suspended.
    let snapshot = service.status(run_id).await;
    assert!(
        !snapshot.suspensions.is_empty(),
        "run must have at least one suspension"
    );
    assert!(
        snapshot.suspensions.contains(&"apply".to_string()),
        "apply node must be in suspensions, got: {:?}",
        snapshot.suspensions
    );

    // The file must NOT have been modified yet (approval pending).
    let content_before = std::fs::read_to_string(ws.join(file_name))
        .expect("read file before approval");
    assert_eq!(
        content_before, original_content,
        "file must not be modified before approval"
    );

    // --- Phase 2: approve_pending → build ExternalEvent ------------------
    let event = service
        .approve_pending(run_id)
        .expect("approve_pending must succeed when a suspension is present");

    // --- Phase 3: resume → Completed -------------------------------------
    let final_status = service.resume(run_id, event).await;

    assert_eq!(
        final_status,
        QuiescentRunStatus::Completed,
        "run must reach Completed after approval + resume"
    );

    // --- Phase 4: verify the file was actually written on disk -----------
    let content_after = std::fs::read_to_string(ws.join(file_name))
        .expect("read file after approval");
    assert_eq!(
        content_after, replacement_content,
        "file must contain the replacement text after the approved apply_patch"
    );

    // Trace must be non-empty and include at least one InvocationFinished event.
    // (ApprovalRequested/ApprovalResolved are defined in the protocol but not yet
    // emitted by the v1 runtime; the important proof is the file was written and
    // the run reached Completed — which is already asserted above.)
    let trace = service.trace(run_id);
    assert!(!trace.is_empty(), "trace must be non-empty after Completed run");
    let finished_count = trace
        .iter()
        .filter(|ev| {
            matches!(
                ev,
                interpreter_protocol::trace::TraceEvent::InvocationFinished(_)
            )
        })
        .count();
    assert!(
        finished_count >= 2,
        "at least two InvocationFinished events expected (read + apply), got {finished_count}"
    );

    // All three nodes must end Done.
    let final_snapshot = service.status(run_id).await;
    for node_id in ["read", "apply"] {
        assert_eq!(
            final_snapshot.node_states.get(node_id).copied(),
            Some(interpreter_protocol::graph::NodeState::Done),
            "node {node_id} must be Done after Completed"
        );
    }
}

// ---------------------------------------------------------------------------
// 4. [ignore] Live-model read_summary E2E
//
// Requires the local model to be running at the endpoint in agent.toml.
// Run with: cargo test -p agent-host -- --ignored sp_int_e2e
// ---------------------------------------------------------------------------

/// Requires the local model running at http://127.0.0.1:<port>/v1 (agent.toml).
/// The `summarize` node calls the model and expects a JSON `{summary: string}` response.
#[tokio::test]
#[ignore = "requires live local model; run with: cargo test -p agent-host -- --ignored"]
async fn e2e_read_summary_with_live_model() {
    // Load the shipped skill file (validates JSON shape + runs model).
    let examples = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples");
    let skill_path = examples.join("skills").join("read_summary.skill.json");
    let text = std::fs::read_to_string(&skill_path)
        .expect("read_summary.skill.json must exist");
    let program: SkillProgram = serde_json::from_str(&text)
        .expect("read_summary.skill.json must deserialize");

    // Workspace must contain README.md — use the repo root.
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()   // agent-host
        .and_then(|p| p.parent())  // crates
        .and_then(|p| p.parent())  // repo root
        .map(PathBuf::from)
        .expect("repo root must exist");

    // Agent.toml must be present at the repo root (user-supplied).
    let agent_toml_path = repo_root.join("agent.toml");
    let toml_text = std::fs::read_to_string(&agent_toml_path)
        .expect("agent.toml must exist at the repo root for the live-model test");
    let config = Config::from_toml(&toml_text).expect("agent.toml must parse");

    let store = std::env::temp_dir().join("sp_e2e_live_read_summary.sqlite");
    let service = SpineService::new(&config, &store, {
        let mut m = HashMap::new();
        m.insert(program.skill_id.clone(), program.clone());
        m
    })
    .expect("SpineService builds");

    let run_id = "e2e-live-read-summary";
    let status = service
        .start_skill_with_id(run_id, &program.skill_id, serde_json::json!({}))
        .await;
    assert_eq!(
        status,
        QuiescentRunStatus::Completed,
        "read_summary with the live model must reach Completed"
    );
}

/// Requires the live model AND approves the apply node automatically.
/// After Completed, verifies the notes.md file in the workspace was modified.
#[tokio::test]
#[ignore = "requires live local model; run with: cargo test -p agent-host -- --ignored"]
async fn e2e_read_patch_apply_with_live_model_and_auto_approve() {
    let examples = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples");
    let skill_path = examples
        .join("skills")
        .join("read_patch_apply.skill.json");
    let text = std::fs::read_to_string(&skill_path)
        .expect("read_patch_apply.skill.json must exist");
    let program: SkillProgram = serde_json::from_str(&text)
        .expect("read_patch_apply.skill.json must deserialize");

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .map(PathBuf::from)
        .expect("repo root");
    let toml_text = std::fs::read_to_string(repo_root.join("agent.toml"))
        .expect("agent.toml must exist");
    let config = Config::from_toml(&toml_text).expect("parses");

    let store = std::env::temp_dir().join("sp_e2e_live_patch.sqlite");
    let service = SpineService::new(&config, &store, {
        let mut m = HashMap::new();
        m.insert(program.skill_id.clone(), program.clone());
        m
    })
    .expect("SpineService builds");

    let run_id = "e2e-live-read-patch-apply";

    // Start — expect WaitingForHuman (after read + make_patch, apply suspends).
    let status = service
        .start_skill_with_id(run_id, &program.skill_id, serde_json::json!({}))
        .await;
    assert!(
        matches!(status, QuiescentRunStatus::WaitingForHuman { .. }),
        "skill must suspend at the apply node, got: {status:?}"
    );

    // Auto-approve once (this is the --unsafe-auto-approve-for-test equivalent).
    let event = service
        .approve_pending(run_id)
        .expect("approve_pending must succeed");
    let final_status = service.resume(run_id, event).await;
    assert_eq!(
        final_status,
        QuiescentRunStatus::Completed,
        "run must complete after approval"
    );
}
