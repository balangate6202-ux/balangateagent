//! Tauri desktop shell. The frontend is a WebView (no system permissions); every
//! action goes through Tauri commands into the Rust security kernel, exactly as the
//! architecture requires (single trusted boundary, model has no execution rights).
//!
//! This reuses the agent-runtime IPC *contract* (the ClientRequest/ServerEvent shapes)
//! but the transport is in-process Tauri invoke/emit rather than a socket — so there is
//! no separate UI process. Commands map to start/approve/deny/cancel; the backend emits
//! `server-event` payloads (tool_status / approval_request / result / error) the same
//! way the socket server does.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::time::Duration;

use agent_core::{ApprovalCard, ConnectorCapability};
use agent_runtime::config::ProviderKindConfig;
use agent_runtime::{
    component_views, AgentOutcome, AgentSession, ComponentRegistry, ComponentView,
    CompositeExecutor, Config, LlamaProvider, ShellExecutor, TokenSink, ToolRegistry, ToolSpec,
    WorkspaceExecutor,
};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, State};
use tokio::sync::Mutex;

type HostSession = AgentSession<LlamaProvider, CompositeExecutor>;

const DEFAULT_CONFIG: &str = r#"
[workspace]
root = "."
[model]
default = "qwen-local"
[[model.providers]]
id = "qwen-local"
kind = "local"
endpoint = "http://127.0.0.1:1234"
model = "qwen/qwen3.6-35b-a3b"
"#;

struct AppState {
    config: Config,
    session: Mutex<Option<HostSession>>,
    emitted: Mutex<usize>,
    components: ComponentRegistry,
}

/// Read-only: the component palette (each component's id/kind/kernel-risk/description).
#[tauri::command]
fn list_components(state: State<'_, AppState>) -> Vec<ComponentView> {
    component_views(&state.components)
}

/// Read-only: the configured model/API providers, marking the default.
#[tauri::command]
fn list_providers(state: State<'_, AppState>) -> Vec<Value> {
    state
        .config
        .model
        .providers
        .iter()
        .map(|provider| {
            json!({
                "id": provider.id,
                "kind": format!("{:?}", provider.kind),
                "model": provider.model,
                "is_default": provider.id == state.config.model.default,
            })
        })
        .collect()
}

#[tauri::command]
async fn start_task(
    app: AppHandle,
    state: State<'_, AppState>,
    task: String,
) -> Result<(), String> {
    let mut session = build_session(&state.config).map_err(|e| e.to_string())?;
    *state.emitted.lock().await = 0;
    let forwarder = begin_stream(&app, &mut session);
    let outcome = session.start(&task).await;
    end_stream(&mut session, forwarder).await;
    let outcome = outcome.map_err(|e| e.to_string())?;
    emit_outcome(&app, &state, &outcome).await;
    *state.session.lock().await = Some(session);
    Ok(())
}

#[tauri::command]
async fn approve(
    app: AppHandle,
    state: State<'_, AppState>,
    approval_id: String,
) -> Result<(), String> {
    let mut guard = state.session.lock().await;
    let session = guard.as_mut().ok_or("no active session")?;
    // Verify the id matches the pending call before authorizing (no batch/stale approval).
    if session.pending_approval_id().as_deref() != Some(&approval_id) {
        return Err("stale or mismatched approval id".into());
    }
    let forwarder = begin_stream(&app, session);
    let outcome = session.approve().await;
    end_stream(session, forwarder).await;
    let outcome = outcome.map_err(|e| e.to_string())?;
    emit_outcome(&app, &state, &outcome).await;
    Ok(())
}

#[tauri::command]
async fn deny(
    app: AppHandle,
    state: State<'_, AppState>,
    approval_id: String,
    reason: String,
) -> Result<(), String> {
    let mut guard = state.session.lock().await;
    let session = guard.as_mut().ok_or("no active session")?;
    if session.pending_approval_id().as_deref() != Some(&approval_id) {
        return Err("stale or mismatched approval id".into());
    }
    let forwarder = begin_stream(&app, session);
    let outcome = session.deny(&reason).await;
    end_stream(session, forwarder).await;
    let outcome = outcome.map_err(|e| e.to_string())?;
    emit_outcome(&app, &state, &outcome).await;
    Ok(())
}

/// Attach a live `TokenSink` to the session and spawn a task that forwards each streamed
/// fragment to the WebView as a `token` event, so the model's answer appears live instead
/// of all at once. Pair with `end_stream` once the turn finishes.
fn begin_stream(app: &AppHandle, session: &mut HostSession) -> tokio::task::JoinHandle<()> {
    let (sink, mut tokens) = TokenSink::channel();
    session.set_token_sink(sink);
    let app_tokens = app.clone();
    tokio::spawn(async move {
        while let Some(text) = tokens.recv().await {
            let _ = app_tokens.emit("server-event", json!({ "type": "token", "text": text }));
        }
    })
}

/// Drop the session's token sink so the channel closes, then wait for the forwarder to
/// drain the last fragments and exit.
async fn end_stream(session: &mut HostSession, forwarder: tokio::task::JoinHandle<()>) {
    session.set_token_sink(TokenSink::none());
    let _ = forwarder.await;
}

#[tauri::command]
async fn cancel(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let mut guard = state.session.lock().await;
    if let Some(session) = guard.as_mut() {
        session.cancel().map_err(|e| e.to_string())?;
    }
    let _ = app.emit("server-event", json!({ "type": "cancelled" }));
    Ok(())
}

/// Emit newly recorded audit entries as `tool_status`, then the terminal/pause event —
/// the same translation the socket server performs.
async fn emit_outcome(app: &AppHandle, state: &AppState, outcome: &AgentOutcome) {
    let audit = outcome.audit();
    let mut emitted = state.emitted.lock().await;
    for record in &audit[*emitted..] {
        let _ = app.emit(
            "server-event",
            json!({
                "type": "tool_status",
                "call_id": record.call_id,
                "tool": record.tool,
                "action": record.action,
                "decision": record.decision,
                "detail": record.detail,
            }),
        );
    }
    *emitted = audit.len();

    let event = match outcome {
        AgentOutcome::Responded { response, .. } => json!({
            "type": "result",
            "response": response,
            "evidence": outcome.completion_evidence().executed_actions,
        }),
        AgentOutcome::AwaitingApproval { card, .. } => {
            // approval_id = the awaiting call's id (recorded on the needs_approval entry);
            // also embedded in the card so the frontend's single `card` prop carries it.
            let approval_id = audit
                .iter()
                .rev()
                .find(|record| record.decision == "needs_approval")
                .map(|record| record.call_id.clone())
                .unwrap_or_default();
            let mut card_value = card_to_value(card);
            card_value["approval_id"] = json!(approval_id);
            json!({"type":"approval_request","approval_id": approval_id, "card": card_value})
        }
        AgentOutcome::Failed { reason, .. } => json!({"type":"error","message":reason}),
    };
    let _ = app.emit("server-event", event);
}

fn card_to_value(card: &ApprovalCard) -> Value {
    json!({
        "tool": card.tool,
        "action": card.action,
        "parameters": card.parameters,
        "risk": card.risk,
        "reasons": card.reasons,
    })
}

fn build_session(config: &Config) -> anyhow::Result<HostSession> {
    let root = config.workspace.root.clone();
    let provider = config
        .model
        .providers
        .iter()
        .find(|p| p.id == config.model.default)
        .expect("validated: default model exists");
    if provider.kind != ProviderKindConfig::Local {
        anyhow::bail!("the UI MVP supports a local default provider");
    }
    let model = LlamaProvider::new(&provider.endpoint, &provider.model, 0.1);
    let registry = build_registry(&root);
    let executor = CompositeExecutor::new()
        .route("fs", WorkspaceExecutor::new(&root)?)
        .route("shell", ShellExecutor::new(&root, Duration::from_secs(30)));
    Ok(AgentSession::new(model, registry, executor))
}

fn build_registry(root: &str) -> ToolRegistry {
    let read_only = Some(ConnectorCapability::read_only());
    let local_write = Some(ConnectorCapability {
        declared_read_only: false,
        has_external_side_effect: false,
    });
    let mut registry = ToolRegistry::with_workspace(root);
    registry
        .register(ToolSpec {
            function_name: "list_files".into(),
            tool: "fs".into(),
            action: "list".into(),
            description: "List every file in the workspace.".into(),
            capability: read_only,
            uses_workspace: false,
            parameters_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
        })
        .register(ToolSpec {
            function_name: "read_file".into(),
            tool: "fs".into(),
            action: "read".into(),
            description: "Read a workspace file by relative path.".into(),
            capability: read_only,
            uses_workspace: true,
            parameters_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false}),
        })
        .register(ToolSpec {
            function_name: "search_text".into(),
            tool: "fs".into(),
            action: "search".into(),
            description: "Find files whose contents contain a substring.".into(),
            capability: read_only,
            uses_workspace: false,
            parameters_schema: json!({"type":"object","properties":{"needle":{"type":"string"}},"required":["needle"],"additionalProperties":false}),
        })
        .register(ToolSpec {
            function_name: "apply_patch".into(),
            tool: "fs".into(),
            action: "patch".into(),
            description: "Replace an exact unique substring in a workspace file.".into(),
            capability: local_write,
            uses_workspace: true,
            parameters_schema: json!({"type":"object","properties":{"path":{"type":"string"},"expected":{"type":"string"},"replacement":{"type":"string"}},"required":["path","expected","replacement"],"additionalProperties":false}),
        })
        .register(ToolSpec {
            function_name: "run_shell".into(),
            tool: "shell".into(),
            action: "run".into(),
            description: "Run a shell command in the workspace.".into(),
            capability: local_write,
            uses_workspace: false,
            parameters_schema: json!({"type":"object","properties":{"command":{"type":"string"}},"required":["command"],"additionalProperties":false}),
        });
    registry
}

/// Build the component palette from the same tool registry the session uses.
fn build_component_registry(config: &Config) -> ComponentRegistry {
    ComponentRegistry::from_tools(&build_registry(&config.workspace.root))
}

fn load_config() -> Config {
    let source = std::env::var("AGENT_CONFIG")
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .or_else(|| std::fs::read_to_string("agent.toml").ok())
        .unwrap_or_else(|| DEFAULT_CONFIG.to_owned());
    Config::from_toml(&source).expect("valid agent configuration")
}

fn main() {
    let config = load_config();
    let components = build_component_registry(&config);
    tauri::Builder::default()
        .manage(AppState {
            config,
            session: Mutex::new(None),
            emitted: Mutex::new(0),
            components,
        })
        .invoke_handler(tauri::generate_handler![
            start_task,
            approve,
            deny,
            cancel,
            list_components,
            list_providers
        ])
        .run(tauri::generate_context!())
        .expect("failed to launch the desktop agent");
}
