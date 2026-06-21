//! Headless agent host. Loads a TOML config, wires the model gateway and the
//! filesystem + shell tools through the composite executor and the policy gate, and
//! serves agent sessions over the IPC protocol on a localhost socket. This is what a UI
//! (or a CLI client) connects to; it runs without any GUI toolchain.
//!
//! Usage: agent-host [CONFIG_PATH] [BIND_ADDR]
//!   defaults: agent.toml  127.0.0.1:8771
//!
//! The host MVP serves one session at a time and supports a local default provider;
//! concurrency and cloud-default routing are follow-ups.

use std::time::Duration;

use agent_core::ConnectorCapability;
use agent_runtime::config::ProviderKindConfig;
use agent_runtime::{
    AgentSession, CompositeExecutor, Config, LlamaProvider, ShellExecutor, ToolRegistry, ToolSpec,
    WorkspaceExecutor, serve,
};
use anyhow::{Result, bail};
use serde_json::json;

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let config_path = args.next().unwrap_or_else(|| "agent.toml".into());
    let addr = args.next().unwrap_or_else(|| "127.0.0.1:8771".into());

    let source = std::fs::read_to_string(&config_path)?;
    let config = Config::from_toml(&source)?;

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    eprintln!(
        "agent-host listening on {addr} (workspace {})",
        config.workspace.root
    );

    loop {
        let (stream, _peer) = listener.accept().await?;
        match build_session(&config) {
            Ok(session) => {
                let (reader, writer) = stream.into_split();
                if let Err(error) = serve(reader, writer, session).await {
                    eprintln!("session error: {error}");
                }
            }
            Err(error) => eprintln!("could not build session: {error}"),
        }
    }
}

fn build_session(config: &Config) -> Result<AgentSession<LlamaProvider, CompositeExecutor>> {
    let root = config.workspace.root.clone();

    let provider = config
        .model
        .providers
        .iter()
        .find(|p| p.id == config.model.default)
        .expect("validated: default model exists among providers");
    if provider.kind != ProviderKindConfig::Local {
        bail!("agent-host MVP supports a local default provider; configure a local model");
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
            parameters_schema: json!({
                "type":"object","properties":{"path":{"type":"string"}},
                "required":["path"],"additionalProperties":false
            }),
        })
        .register(ToolSpec {
            function_name: "search_text".into(),
            tool: "fs".into(),
            action: "search".into(),
            description: "Find files whose contents contain a substring.".into(),
            capability: read_only,
            uses_workspace: false,
            parameters_schema: json!({
                "type":"object","properties":{"needle":{"type":"string"}},
                "required":["needle"],"additionalProperties":false
            }),
        })
        .register(ToolSpec {
            function_name: "apply_patch".into(),
            tool: "fs".into(),
            action: "patch".into(),
            description: "Replace an exact unique substring in a workspace file.".into(),
            capability: local_write,
            uses_workspace: true,
            parameters_schema: json!({
                "type":"object",
                "properties":{
                    "path":{"type":"string"},
                    "expected":{"type":"string"},
                    "replacement":{"type":"string"}
                },
                "required":["path","expected","replacement"],"additionalProperties":false
            }),
        })
        .register(ToolSpec {
            function_name: "run_shell".into(),
            tool: "shell".into(),
            action: "run".into(),
            description: "Run a shell command in the workspace.".into(),
            capability: local_write,
            uses_workspace: false,
            parameters_schema: json!({
                "type":"object","properties":{"command":{"type":"string"}},
                "required":["command"],"additionalProperties":false
            }),
        });
    registry
}
