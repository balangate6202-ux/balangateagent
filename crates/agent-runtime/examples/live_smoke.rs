//! End-to-end smoke test against a live local model. Requires an OpenAI-compatible
//! server (LM Studio / llama.cpp) reachable at the endpoint below with the named
//! model loaded. Read-only tools only.
//!
//! Run with:
//!   cargo run -p agent-runtime --example live_smoke

use agent_core::ConnectorCapability;
use agent_runtime::{
    AgentOutcome, AgentSession, LlamaProvider, ToolRegistry, ToolSpec, WorkspaceExecutor,
};
use serde_json::json;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let endpoint =
        std::env::var("AGENT_MODEL_ENDPOINT").unwrap_or_else(|_| "http://127.0.0.1:1234".into());
    let model_id =
        std::env::var("AGENT_MODEL_ID").unwrap_or_else(|_| "qwen/qwen3.6-35b-a3b".into());

    // A tiny workspace the agent can explore.
    let workspace = tempfile::tempdir()?;
    std::fs::write(
        workspace.path().join("notes.txt"),
        "Project codename: HALIBUT.\nStatus: green.\n",
    )?;

    let mut registry = ToolRegistry::with_workspace(workspace.path());
    registry
        .register(ToolSpec {
            function_name: "list_files".into(),
            tool: "fs".into(),
            action: "list".into(),
            description: "List every file in the workspace.".into(),
            capability: Some(ConnectorCapability::read_only()),
            uses_workspace: false,
            parameters_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
        })
        .register(ToolSpec {
            function_name: "read_file".into(),
            tool: "fs".into(),
            action: "read".into(),
            description: "Read a workspace file by relative path.".into(),
            capability: Some(ConnectorCapability::read_only()),
            uses_workspace: true,
            parameters_schema: json!({
                "type":"object",
                "properties":{"path":{"type":"string"}},
                "required":["path"],
                "additionalProperties":false
            }),
        });

    let model = LlamaProvider::new(&endpoint, &model_id, 0.1);
    let executor = WorkspaceExecutor::new(workspace.path())?;
    let mut session = AgentSession::new(model, registry, executor);

    println!("Running live agent against {endpoint} ({model_id})...\n");
    let outcome = session
        .start("What is the project codename? Read the notes file to find out.")
        .await?;

    match outcome {
        AgentOutcome::Responded {
            response,
            state,
            audit,
        } => {
            println!("STATE: {state:?}");
            println!("RESPONSE: {response}\n");
            println!("AUDIT TRAIL:");
            for record in audit {
                println!(
                    "  {}.{} -> {} {}",
                    record.tool, record.action, record.decision, record.detail
                );
            }
        }
        other => println!("Unexpected outcome: {other:?}"),
    }
    Ok(())
}
