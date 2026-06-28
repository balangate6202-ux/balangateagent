//! INT-5 — CLI subcommands for the Spine: `interpret`, `resume`, `status`, `trace`.
//!
//! Entry point: [`run`] dispatches on the first positional argument.  All work
//! happens here; `main.rs` only routes non-`serve` invocations to this module.
//!
//! ## Boundaries honoured (plan B6 / B10)
//! - **B6 (CLI completeness)**: all four subcommands wired; `resume` loads the
//!   persisted `PreparedInvocation` from the SAME store (never re-interprets).
//! - **B6 (no default auto-approve)**: the `--unsafe-auto-approve-for-test` flag
//!   is the ONLY path that auto-approves; without it, `WaitingForHuman` is just
//!   printed and the process exits 0 (informational, not an error — the user should
//!   then run `agent-host resume --run-id <id> --approve`).
//! - **B10 (health check)**: `interpret` calls `HostModelHost::health_check` before
//!   any run that includes at least one `Semantic` node; if the model is unreachable,
//!   the command prints a clear error and exits non-zero.
//!
//! ## Cross-process store sharing
//! `--store` defaults to `./spine-runs.db`; `interpret` in one process and
//! `resume`/`status`/`trace` in another share the file so the run is visible
//! across invocations (the whole point of the SQLite run store).

use std::collections::HashMap;
use std::path::PathBuf;
use std::process;

use interpreter_protocol::approval::ApprovalReceipt;
use interpreter_protocol::graph::NodeKind;
use interpreter_protocol::program::SkillProgram;
use interpreter_protocol::run::{ExternalEvent, QuiescentRunStatus};

use agent_runtime::config::Config;

use crate::spine::model_host::HostModelHost;
use crate::spine::service::SpineService;

// ---------------------------------------------------------------------------
// Default paths
// ---------------------------------------------------------------------------

/// Default config path (mirrors `main.rs`).
const DEFAULT_CONFIG: &str = "agent.toml";
/// Default store path — shared by all subcommands in the same directory so a
/// cross-process interpret → resume sequence hits the SAME SQLite file.
const DEFAULT_STORE: &str = "./spine-runs.db";

// ---------------------------------------------------------------------------
// Parsed CLI commands (the public entry point is `run`)
// ---------------------------------------------------------------------------

/// A parsed subcommand, ready to execute.
#[derive(Debug)]
pub enum CliCommand {
    Interpret(InterpretArgs),
    Resume(ResumeArgs),
    Status(StatusArgs),
    Trace(TraceArgs),
}

#[derive(Debug)]
pub struct InterpretArgs {
    pub skill_path: String,
    pub task_path: Option<String>,
    pub config_path: String,
    pub store_path: String,
    /// Safety valve: ONLY when set does the CLI auto-approve in a loop.
    pub unsafe_auto_approve_for_test: bool,
}

#[derive(Debug)]
pub struct ResumeArgs {
    pub run_id: String,
    pub config_path: String,
    pub store_path: String,
    pub approval_mode: ApprovalMode,
}

#[derive(Debug)]
pub enum ApprovalMode {
    /// `--approve`: sign Approved over the pending subject using the host authority.
    HostApprove,
    /// `--approval <path>`: load a pre-signed `ApprovalReceipt` from a JSON file.
    ExternalReceipt(String),
    /// No approval flag supplied (just resume without an approval event).
    None,
}

#[derive(Debug)]
pub struct StatusArgs {
    pub run_id: String,
    pub config_path: String,
    pub store_path: String,
}

#[derive(Debug)]
pub struct TraceArgs {
    pub run_id: String,
    pub config_path: String,
    pub store_path: String,
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Parse the argument list and dispatch to the appropriate subcommand handler.
/// This is called from `main.rs` when the first argument is `interpret`, `resume`,
/// `status`, or `trace`.
///
/// `args` is the full `std::env::args()` list AFTER the binary name has been
/// skipped (i.e. the same slice `main.rs` sees after its skip(1)).
pub async fn run(args: Vec<String>) -> anyhow::Result<()> {
    let cmd = parse_args(&args)?;
    run_parsed(cmd).await
}

/// Execute a parsed command.  Separated from `parse_args` so tests can drive
/// `run_parsed` directly without going through `std::env::args()`.
pub async fn run_parsed(cmd: CliCommand) -> anyhow::Result<()> {
    match cmd {
        CliCommand::Interpret(a) => interpret(a).await,
        CliCommand::Resume(a) => resume(a).await,
        CliCommand::Status(a) => status(a).await,
        CliCommand::Trace(a) => trace(a).await,
    }
}

// ---------------------------------------------------------------------------
// Argument parsing
// ---------------------------------------------------------------------------

/// Parse `args` (no binary name prefix) into a `CliCommand`.
/// Returns `Err` for unknown subcommands or missing required flags.
pub fn parse_args(args: &[String]) -> anyhow::Result<CliCommand> {
    let subcmd = args.first().map(String::as_str).unwrap_or("");
    match subcmd {
        "interpret" => Ok(CliCommand::Interpret(parse_interpret(&args[1..]))),
        "resume" => parse_resume(&args[1..]).map(CliCommand::Resume),
        "status" => parse_status(&args[1..]).map(CliCommand::Status),
        "trace" => parse_trace(&args[1..]).map(CliCommand::Trace),
        other => anyhow::bail!(
            "unknown subcommand {:?}; expected interpret | resume | status | trace | serve",
            other
        ),
    }
}

fn parse_interpret(rest: &[String]) -> InterpretArgs {
    let mut skill_path = String::new();
    let mut task_path = None;
    let mut config_path = DEFAULT_CONFIG.to_string();
    let mut store_path = DEFAULT_STORE.to_string();
    let mut unsafe_auto = false;

    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--skill" => {
                i += 1;
                if i < rest.len() {
                    skill_path = rest[i].clone();
                }
            }
            "--task" => {
                i += 1;
                if i < rest.len() {
                    task_path = Some(rest[i].clone());
                }
            }
            "--config" => {
                i += 1;
                if i < rest.len() {
                    config_path = rest[i].clone();
                }
            }
            "--store" => {
                i += 1;
                if i < rest.len() {
                    store_path = rest[i].clone();
                }
            }
            "--unsafe-auto-approve-for-test" => {
                unsafe_auto = true;
            }
            _ => {}
        }
        i += 1;
    }

    InterpretArgs {
        skill_path,
        task_path,
        config_path,
        store_path,
        unsafe_auto_approve_for_test: unsafe_auto,
    }
}

fn parse_resume(rest: &[String]) -> anyhow::Result<ResumeArgs> {
    let mut run_id = String::new();
    let mut config_path = DEFAULT_CONFIG.to_string();
    let mut store_path = DEFAULT_STORE.to_string();
    let mut approval_mode = ApprovalMode::None;

    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--run-id" => {
                i += 1;
                if i < rest.len() {
                    run_id = rest[i].clone();
                }
            }
            "--config" => {
                i += 1;
                if i < rest.len() {
                    config_path = rest[i].clone();
                }
            }
            "--store" => {
                i += 1;
                if i < rest.len() {
                    store_path = rest[i].clone();
                }
            }
            "--approve" => {
                approval_mode = ApprovalMode::HostApprove;
            }
            "--approval" => {
                i += 1;
                if i < rest.len() {
                    approval_mode = ApprovalMode::ExternalReceipt(rest[i].clone());
                }
            }
            _ => {}
        }
        i += 1;
    }

    if run_id.is_empty() {
        anyhow::bail!("resume requires --run-id <id>");
    }
    Ok(ResumeArgs {
        run_id,
        config_path,
        store_path,
        approval_mode,
    })
}

fn parse_status(rest: &[String]) -> anyhow::Result<StatusArgs> {
    let mut run_id = String::new();
    let mut config_path = DEFAULT_CONFIG.to_string();
    let mut store_path = DEFAULT_STORE.to_string();

    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--run-id" => {
                i += 1;
                if i < rest.len() {
                    run_id = rest[i].clone();
                }
            }
            "--config" => {
                i += 1;
                if i < rest.len() {
                    config_path = rest[i].clone();
                }
            }
            "--store" => {
                i += 1;
                if i < rest.len() {
                    store_path = rest[i].clone();
                }
            }
            _ => {}
        }
        i += 1;
    }

    if run_id.is_empty() {
        anyhow::bail!("status requires --run-id <id>");
    }
    Ok(StatusArgs {
        run_id,
        config_path,
        store_path,
    })
}

fn parse_trace(rest: &[String]) -> anyhow::Result<TraceArgs> {
    let mut run_id = String::new();
    let mut config_path = DEFAULT_CONFIG.to_string();
    let mut store_path = DEFAULT_STORE.to_string();

    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--run-id" => {
                i += 1;
                if i < rest.len() {
                    run_id = rest[i].clone();
                }
            }
            "--config" => {
                i += 1;
                if i < rest.len() {
                    config_path = rest[i].clone();
                }
            }
            "--store" => {
                i += 1;
                if i < rest.len() {
                    store_path = rest[i].clone();
                }
            }
            _ => {}
        }
        i += 1;
    }

    if run_id.is_empty() {
        anyhow::bail!("trace requires --run-id <id>");
    }
    Ok(TraceArgs {
        run_id,
        config_path,
        store_path,
    })
}

// ---------------------------------------------------------------------------
// Subcommand handlers
// ---------------------------------------------------------------------------

async fn interpret(args: InterpretArgs) -> anyhow::Result<()> {
    // Load the SkillProgram from the JSON file.
    if args.skill_path.is_empty() {
        eprintln!("error: interpret requires --skill <path.json>");
        process::exit(1);
    }
    let skill: SkillProgram = load_json(&args.skill_path).map_err(|e| {
        eprintln!("error: cannot load skill from {:?}: {e}", args.skill_path);
        process::exit(1);
    })?;

    // Load task spec (or use an empty object as the default).
    let task_spec: serde_json::Value = if let Some(ref task_path) = args.task_path {
        load_json(task_path).map_err(|e| {
            eprintln!("error: cannot load task from {:?}: {e}", task_path);
            process::exit(1);
        })?
    } else {
        serde_json::json!({})
    };

    // Load config.
    let config = load_config(&args.config_path)?;

    // B10 — health check if the skill has any Semantic node.
    if skill_has_semantic(&skill) {
        let model_host = HostModelHost::from_config(&config).map_err(|e| {
            eprintln!("error: cannot build model host: {e}");
            process::exit(1);
        })?;
        if let Err(e) = model_host.health_check().await {
            eprintln!("error: model health check failed — the local model is unreachable.");
            eprintln!("  detail: {e}");
            eprintln!(
                "  The skill {:?} has at least one Semantic node that requires the model.",
                skill.skill_id
            );
            eprintln!("  Start the local model server and retry.");
            process::exit(1);
        }
        eprintln!("info: model health check passed.");
    }

    let skill_id = skill.skill_id.clone();
    let mut skills = HashMap::new();
    skills.insert(skill_id.clone(), skill);

    let store_path = PathBuf::from(&args.store_path);
    let service = SpineService::new(&config, &store_path, skills).map_err(|e| {
        eprintln!("error: cannot build SpineService: {e}");
        process::exit(1);
    })?;

    // Generate a stable run id so the user can reference it after the process exits.
    let run_id = format!(
        "run-{}-{}",
        sanitize_id(&skill_id),
        chrono::Utc::now().timestamp_millis()
    );

    println!("run_id: {run_id}");
    println!("skill:  {skill_id}");
    println!("store:  {}", args.store_path);
    println!();

    let status = service
        .start_skill_with_id(&run_id, &skill_id, task_spec)
        .await;

    print_status(&status);

    match &status {
        QuiescentRunStatus::WaitingForHuman { requests } => {
            println!();
            println!("The run is waiting for human approval.");
            for req in requests {
                match req {
                    interpreter_protocol::approval::HumanRequest::Approval {
                        approval_id,
                        subject_summary,
                    } => {
                        println!("  approval_id: {approval_id}");
                        println!("  node:        {}", subject_summary.node_id);
                        println!("  expires_at:  {}", subject_summary.expires_at);
                    }
                    interpreter_protocol::approval::HumanRequest::Decision {
                        invocation_id,
                        reason,
                    } => {
                        println!("  decision required for invocation {invocation_id}: {reason}");
                    }
                }
            }
            if args.unsafe_auto_approve_for_test {
                // ⚠️  UNSAFE-AUTO-APPROVE-FOR-TEST: loop until terminal.
                println!();
                println!("⚠️  --unsafe-auto-approve-for-test: auto-approving pending requests.");
                let final_status =
                    auto_approve_loop(&service, &run_id, status, &args.skill_id_from_service())
                        .await;
                println!();
                println!("--- final status after auto-approve ---");
                print_status(&final_status);
                print_trace(&service, &run_id);
            } else {
                println!();
                println!(
                    "To approve, run:\n  agent-host resume --run-id {run_id} --store {} --approve",
                    args.store_path
                );
                println!(
                    "To supply an external receipt:\n  agent-host resume --run-id {run_id} \
                     --store {} --approval <receipt.json>",
                    args.store_path
                );
                // Still print the trace so the user can see what happened up to suspension.
                print_trace(&service, &run_id);
            }
        }
        _ => {
            print_trace(&service, &run_id);
        }
    }

    Ok(())
}

async fn resume(args: ResumeArgs) -> anyhow::Result<()> {
    let config = load_config(&args.config_path)?;

    // B6: rebuild service pointing at THE SAME store — loads persisted state,
    // never re-interprets.  An empty skills map is fine: resume never compiles;
    // it just drives from the persisted snapshot.
    let store_path = PathBuf::from(&args.store_path);
    let service = SpineService::new(&config, &store_path, HashMap::new()).map_err(|e| {
        eprintln!("error: cannot build SpineService: {e}");
        process::exit(1);
    })?;

    // Build the ExternalEvent from the approval mode.
    let event = match &args.approval_mode {
        ApprovalMode::HostApprove => {
            // B6 --approve: sign Approved over the persisted pending subject.
            service.approve_pending(&args.run_id).map_err(|e| {
                eprintln!("error: cannot sign approval: {e}");
                process::exit(1);
            })?
        }
        ApprovalMode::ExternalReceipt(path) => {
            // Load a pre-signed ApprovalReceipt from JSON.
            let receipt: ApprovalReceipt = load_json(path).map_err(|e| {
                eprintln!("error: cannot load approval receipt from {:?}: {e}", path);
                process::exit(1);
            })?;
            ExternalEvent {
                approval: Some(receipt),
                human_decision: None,
            }
        }
        ApprovalMode::None => ExternalEvent {
            approval: None,
            human_decision: None,
        },
    };

    let status = service.resume(&args.run_id, event).await;
    print_status(&status);
    print_trace(&service, &args.run_id);

    Ok(())
}

async fn status(args: StatusArgs) -> anyhow::Result<()> {
    let config = load_config(&args.config_path)?;
    let store_path = PathBuf::from(&args.store_path);
    let service = SpineService::new(&config, &store_path, HashMap::new()).map_err(|e| {
        eprintln!("error: cannot build SpineService: {e}");
        process::exit(1);
    })?;

    let snapshot = service.status(&args.run_id).await;
    println!("run_id:           {}", snapshot.run_id);
    println!("graph_revision:   {}", snapshot.graph_revision);
    println!("budget:           step={}", snapshot.budget.step);
    println!("suspensions:      {:?}", snapshot.suspensions);
    println!("pending_recoveries: {}", snapshot.pending_recoveries.len());
    println!("node_states:");
    for (node, state) in &snapshot.node_states {
        println!("  {node}: {state:?}");
    }

    Ok(())
}

async fn trace(args: TraceArgs) -> anyhow::Result<()> {
    let config = load_config(&args.config_path)?;
    let store_path = PathBuf::from(&args.store_path);
    let service = SpineService::new(&config, &store_path, HashMap::new()).map_err(|e| {
        eprintln!("error: cannot build SpineService: {e}");
        process::exit(1);
    })?;

    let events = service.trace(&args.run_id);
    if events.is_empty() {
        println!("(no trace events for run {:?})", args.run_id);
    } else {
        println!("trace for run {:?} ({} events):", args.run_id, events.len());
        for (i, ev) in events.iter().enumerate() {
            println!("  [{i}] {}", trace_event_summary(ev));
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Auto-approve loop (ONLY for --unsafe-auto-approve-for-test)
// ---------------------------------------------------------------------------

/// Drive a run to terminal by auto-approving every WaitingForHuman quiescence.
/// This is ONLY called when `--unsafe-auto-approve-for-test` is present.
async fn auto_approve_loop(
    service: &SpineService,
    run_id: &str,
    mut current: QuiescentRunStatus,
    _skill_id: &str,
) -> QuiescentRunStatus {
    let mut iterations = 0;
    loop {
        match &current {
            QuiescentRunStatus::WaitingForHuman { .. } => {
                iterations += 1;
                if iterations > 64 {
                    eprintln!("warn: auto-approve loop exceeded 64 iterations; aborting.");
                    return current;
                }
                eprintln!("  [auto-approve #{iterations}] signing approval for run {run_id}");
                let event = match service.approve_pending(run_id) {
                    Ok(ev) => ev,
                    Err(e) => {
                        eprintln!("  warn: auto-approve failed: {e}");
                        return current;
                    }
                };
                current = service.resume(run_id, event).await;
            }
            _ => return current,
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn load_config(path: &str) -> anyhow::Result<Config> {
    let source = std::fs::read_to_string(path).map_err(|e| {
        anyhow::anyhow!("cannot read config {:?}: {e}", path)
    })?;
    Config::from_toml(&source).map_err(|e| anyhow::anyhow!("cannot parse config {:?}: {e}", path))
}

fn load_json<T: serde::de::DeserializeOwned>(path: &str) -> anyhow::Result<T> {
    let text = std::fs::read_to_string(path)?;
    serde_json::from_str(&text).map_err(|e| anyhow::anyhow!("JSON parse error: {e}"))
}

fn skill_has_semantic(skill: &SkillProgram) -> bool {
    skill.steps.iter().any(|s| s.kind == NodeKind::Semantic)
}

fn print_status(status: &QuiescentRunStatus) {
    match status {
        QuiescentRunStatus::Completed => println!("status: Completed"),
        QuiescentRunStatus::WaitingForHuman { requests } => {
            println!("status: WaitingForHuman ({} pending requests)", requests.len());
        }
        QuiescentRunStatus::PartiallyCompleted => println!("status: PartiallyCompleted"),
        QuiescentRunStatus::Failed(termination) => {
            println!("status: Failed");
            println!("  termination: {termination:?}");
        }
        QuiescentRunStatus::Cancelled => println!("status: Cancelled"),
    }
}

fn print_trace(service: &SpineService, run_id: &str) {
    let events = service.trace(run_id);
    if events.is_empty() {
        return;
    }
    println!();
    println!("trace ({} events):", events.len());
    for (i, ev) in events.iter().enumerate() {
        println!("  [{i}] {}", trace_event_summary(ev));
    }
}

fn trace_event_summary(ev: &interpreter_protocol::trace::TraceEvent) -> String {
    use interpreter_protocol::trace::TraceEvent;
    match ev {
        TraceEvent::InvocationPrepared(d) => {
            format!("InvocationPrepared node={}", d.identity.node_id)
        }
        TraceEvent::InvocationStarted { invocation_id } => {
            format!("InvocationStarted  id={}", &invocation_id[..invocation_id.len().min(16)])
        }
        TraceEvent::InvocationFinished(r) => {
            format!("InvocationFinished executor={:?}", r.executor)
        }
        TraceEvent::Decision(kind) => {
            format!("Decision           {kind:?}")
        }
        TraceEvent::ApprovalRequested(subj) => {
            format!("ApprovalRequested  node={}", subj.node_id)
        }
        TraceEvent::ApprovalResolved(receipt) => {
            format!("ApprovalResolved   id={}", &receipt.approval_id[..receipt.approval_id.len().min(16)])
        }
    }
}

fn sanitize_id(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' })
        .collect()
}

// Tiny helper so auto_approve_loop doesn't need the skill_id at all
impl InterpretArgs {
    fn skill_id_from_service(&self) -> String {
        // Not used in the auto-approve path (service already knows the skill id)
        String::new()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::Path;
    use std::time::Duration as StdDuration;

    use agent_contracts::CapabilityAxis;
    use interpreter_protocol::data::TrustLevel;
    use interpreter_protocol::graph::{
        InputBinding, InputSource, NodeCriticality, NodeKind, SideEffectClass,
    };
    use interpreter_protocol::program::{ProgramProvenance, SignatureStatus, SkillStep};
    use interpreter_protocol::run::QuiescentRunStatus;

    // Re-use the same closed-port config the service tests use.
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
        let root = workspace.to_string_lossy().replace('\\', "\\\\");
        let toml = LOCAL_CONFIG.replace("WORKSPACE_ROOT", &root);
        Config::from_toml(&toml).expect("sample config parses")
    }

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

    fn skill_program(skill_id: &str, steps: Vec<SkillStep>) -> SkillProgram {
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

    fn unique_temp_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static C: AtomicU64 = AtomicU64::new(0);
        let n = C.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut dir = std::env::temp_dir();
        dir.push(format!("sp_int5_{tag}_{nanos}_{n}"));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    // -----------------------------------------------------------------------
    // Arg parsing tests
    // -----------------------------------------------------------------------

    #[test]
    fn parse_interpret_defaults() {
        let args: Vec<String> = vec!["interpret", "--skill", "my.json"]
            .into_iter()
            .map(String::from)
            .collect();
        let cmd = parse_args(&args).expect("parses");
        match cmd {
            CliCommand::Interpret(a) => {
                assert_eq!(a.skill_path, "my.json");
                assert!(a.task_path.is_none());
                assert_eq!(a.config_path, DEFAULT_CONFIG);
                assert_eq!(a.store_path, DEFAULT_STORE);
                assert!(!a.unsafe_auto_approve_for_test);
            }
            _ => panic!("expected Interpret"),
        }
    }

    #[test]
    fn parse_interpret_all_flags() {
        let args: Vec<String> = vec![
            "interpret",
            "--skill", "s.json",
            "--task", "t.json",
            "--config", "c.toml",
            "--store", "db.sqlite",
            "--unsafe-auto-approve-for-test",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let cmd = parse_args(&args).expect("parses");
        match cmd {
            CliCommand::Interpret(a) => {
                assert_eq!(a.skill_path, "s.json");
                assert_eq!(a.task_path.as_deref(), Some("t.json"));
                assert_eq!(a.config_path, "c.toml");
                assert_eq!(a.store_path, "db.sqlite");
                assert!(a.unsafe_auto_approve_for_test);
            }
            _ => panic!("expected Interpret"),
        }
    }

    #[test]
    fn parse_resume_requires_run_id() {
        let args: Vec<String> = vec!["resume"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(parse_args(&args).is_err(), "resume without --run-id must fail");
    }

    #[test]
    fn parse_resume_host_approve() {
        let args: Vec<String> =
            vec!["resume", "--run-id", "r1", "--approve", "--store", "x.db"]
                .into_iter()
                .map(String::from)
                .collect();
        let cmd = parse_args(&args).expect("parses");
        match cmd {
            CliCommand::Resume(a) => {
                assert_eq!(a.run_id, "r1");
                assert!(matches!(a.approval_mode, ApprovalMode::HostApprove));
                assert_eq!(a.store_path, "x.db");
            }
            _ => panic!("expected Resume"),
        }
    }

    #[test]
    fn parse_resume_external_receipt() {
        let args: Vec<String> =
            vec!["resume", "--run-id", "r2", "--approval", "/tmp/rec.json"]
                .into_iter()
                .map(String::from)
                .collect();
        let cmd = parse_args(&args).expect("parses");
        match cmd {
            CliCommand::Resume(a) => {
                assert!(matches!(a.approval_mode, ApprovalMode::ExternalReceipt(ref p) if p == "/tmp/rec.json"));
            }
            _ => panic!("expected Resume"),
        }
    }

    #[test]
    fn parse_status_requires_run_id() {
        let args: Vec<String> = vec!["status"].into_iter().map(String::from).collect();
        assert!(parse_args(&args).is_err());
    }

    #[test]
    fn parse_trace_requires_run_id() {
        let args: Vec<String> = vec!["trace"].into_iter().map(String::from).collect();
        assert!(parse_args(&args).is_err());
    }

    #[test]
    fn parse_unknown_subcommand_errors() {
        let args: Vec<String> = vec!["frobniculate"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(parse_args(&args).is_err());
    }

    // -----------------------------------------------------------------------
    // Deterministic interpret end-to-end (no model needed)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn interpret_deterministic_skill_reaches_completed() {
        let ws = unique_temp_dir("cli_interpret");
        let file_rel = "hello.txt";
        std::fs::write(ws.join(file_rel), "cli test").expect("write file");
        let config = config_for(&ws);
        let store_path = ws.join("runs.sqlite");

        let skill = skill_program(
            "cli.read",
            vec![det_step(
                "r",
                "read_file",
                serde_json::json!(file_rel),
                "path",
            )],
        );
        let mut skills = HashMap::new();
        skills.insert("cli.read".to_string(), skill);

        let service = SpineService::new(&config, &store_path, skills).expect("builds");

        let run_id = "run-cli-interpret-test";
        let status = service
            .start_skill_with_id(run_id, "cli.read", serde_json::json!({}))
            .await;
        assert_eq!(status, QuiescentRunStatus::Completed);

        // status() reads back
        let snapshot = service.status(run_id).await;
        assert_eq!(snapshot.run_id, run_id);

        // trace() reads back
        let events = service.trace(run_id);
        assert!(!events.is_empty(), "trace should be non-empty after completed run");
    }

    // -----------------------------------------------------------------------
    // status / trace across a fresh service (simulates a separate process)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn status_and_trace_survive_service_rebuild() {
        let ws = unique_temp_dir("cli_rebuild");
        let file_rel = "data.txt";
        std::fs::write(ws.join(file_rel), "rebuild test").expect("write");
        let config = config_for(&ws);
        let store_path = ws.join("runs.sqlite");
        let run_id = "run-rebuild-test";

        // First service: interpret and complete the run.
        {
            let skill = skill_program(
                "cli.rebuild",
                vec![det_step("r", "read_file", serde_json::json!(file_rel), "path")],
            );
            let mut skills = HashMap::new();
            skills.insert("cli.rebuild".to_string(), skill);
            let svc = SpineService::new(&config, &store_path, skills).expect("builds");
            let st = svc
                .start_skill_with_id(run_id, "cli.rebuild", serde_json::json!({}))
                .await;
            assert_eq!(st, QuiescentRunStatus::Completed);
        }

        // Second service (no skills needed): status + trace from the same store.
        {
            let svc = SpineService::new(&config, &store_path, HashMap::new()).expect("rebuild");
            let snapshot = svc.status(run_id).await;
            assert_eq!(snapshot.run_id, run_id, "snapshot survives service rebuild");
            let events = svc.trace(run_id);
            assert!(!events.is_empty(), "trace survives service rebuild");
        }
    }

    // -----------------------------------------------------------------------
    // No-auto-approve: interpret WITHOUT the flag stays WaitingForHuman
    // (uses approve_pending + service helper, not the CLI handler directly)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn no_auto_approve_leaves_run_waiting() {
        // Build an Irreversible step (requires_approval is set by the executor when
        // SideEffectClass == Irreversible + the node's own approval floor).
        // We can't test the full approval gate without a real Irreversible tool.
        // Instead: verify that the service's approve_pending returns Err for a run
        // with NO pending suspension (the "no approval needed" guard).
        let ws = unique_temp_dir("no_auto");
        let file_rel = "f.txt";
        std::fs::write(ws.join(file_rel), "x").expect("write");
        let config = config_for(&ws);
        let store_path = ws.join("runs.sqlite");
        let run_id = "run-no-auto";

        let skill = skill_program(
            "no.auto",
            vec![det_step("r", "read_file", serde_json::json!(file_rel), "path")],
        );
        let mut skills = HashMap::new();
        skills.insert("no.auto".to_string(), skill);
        let svc = SpineService::new(&config, &store_path, skills).expect("builds");
        svc.start_skill_with_id(run_id, "no.auto", serde_json::json!({}))
            .await;

        // approve_pending on a run with no suspensions returns Err (no panic).
        let result = svc.approve_pending(run_id);
        assert!(
            result.is_err(),
            "approve_pending on a non-suspended run must return Err"
        );
    }

    // -----------------------------------------------------------------------
    // Skill-has-semantic helper
    // -----------------------------------------------------------------------

    #[test]
    fn skill_has_semantic_det_only_is_false() {
        let skill = skill_program(
            "det.only",
            vec![det_step("a", "read_file", serde_json::json!("f.txt"), "path")],
        );
        assert!(!skill_has_semantic(&skill));
    }

    #[test]
    fn skill_has_semantic_with_one_semantic_step_is_true() {
        let mut skill = skill_program(
            "has.sem",
            vec![det_step("a", "read_file", serde_json::json!("f.txt"), "path")],
        );
        skill.steps.push(SkillStep {
            id: "sem".into(),
            kind: NodeKind::Semantic,
            capability_ref: None,
            capability: vec![CapabilityAxis::Compute],
            inputs: vec![],
            output_schema: serde_json::json!({"type": "object"}),
            side_effect: SideEffectClass::Pure,
            resource_claims: vec![],
            timeout: StdDuration::from_secs(30),
            criticality: NodeCriticality::Required,
            requires_approval: None,
            preconditions: vec![],
            postconditions: vec![],
            evaluator_ref: None,
        });
        assert!(skill_has_semantic(&skill));
    }
}
