//! MCP tools through a full session, alongside a filesystem tool via the composite
//! executor. Read-only MCP tools run without approval; uncatalogued (unknown-capability)
//! MCP tools require approval; MCP args carrying a secret are blocked.

use std::future::Future;
use std::pin::Pin;

use agent_core::ConnectorCapability;
use agent_runtime::{
    AgentOutcome, AgentSession, CompositeExecutor, McpExecutor, McpToolSpec, McpTransport,
    ScriptedModel, ToolRegistry, WorkspaceExecutor, model::AssistantTurn, register_mcp_tools,
};
use serde_json::{Value, json};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send + 'a>>;

struct FakeServer;
impl McpTransport for FakeServer {
    fn list_tools(&self) -> BoxFuture<'_, Vec<McpToolSpec>> {
        Box::pin(async {
            Ok(vec![
                McpToolSpec {
                    name: "get_forecast".into(),
                    description: "Read the weather forecast".into(),
                    parameters_schema: json!({"type":"object"}),
                },
                McpToolSpec {
                    name: "post_alert".into(),
                    description: "Publish an alert".into(),
                    parameters_schema: json!({"type":"object"}),
                },
            ])
        })
    }
    fn call_tool<'a>(&'a self, name: &'a str, args: &'a Value) -> BoxFuture<'a, Value> {
        Box::pin(async move { Ok(json!({"called": name, "args": args})) })
    }
}

async fn registry_with_mcp() -> ToolRegistry {
    let mut registry = ToolRegistry::with_workspace(".");
    let discovered = FakeServer.list_tools().await.unwrap();
    // Local catalog: get_forecast is read-only; post_alert is left uncatalogued.
    let catalog = agent_runtime::McpCapabilityCatalog::from([(
        "get_forecast".to_string(),
        ConnectorCapability::read_only(),
    )]);
    register_mcp_tools(&mut registry, "mcp:weather", &discovered, &catalog);
    registry
}

fn composite(workspace: &std::path::Path) -> CompositeExecutor {
    CompositeExecutor::new()
        .route("fs", WorkspaceExecutor::new(workspace).unwrap())
        .route("mcp:weather", McpExecutor::new("mcp:weather", FakeServer))
}

#[tokio::test]
async fn read_only_mcp_tool_runs_without_approval() {
    let ws = tempfile::tempdir().unwrap();
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "mcp:weather:get_forecast", r#"{"city":"Beijing"}"#),
        AssistantTurn::message("Forecast retrieved."),
    ]);
    let mut session = AgentSession::new(model, registry_with_mcp().await, composite(ws.path()));

    match session.start("weather?").await.unwrap() {
        AgentOutcome::Responded { audit, .. } => {
            assert_eq!(audit.len(), 1);
            assert_eq!(audit[0].decision, "executed");
            assert_eq!(audit[0].tool, "mcp:weather");
        }
        other => panic!("expected Responded, got {other:?}"),
    }
}

#[tokio::test]
async fn uncatalogued_mcp_tool_requires_approval_then_runs() {
    let ws = tempfile::tempdir().unwrap();
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "mcp:weather:post_alert", r#"{"text":"storm"}"#),
        AssistantTurn::message("Alert posted."),
    ]);
    let mut session = AgentSession::new(model, registry_with_mcp().await, composite(ws.path()));

    // Unknown capability -> approval required, nothing executed yet.
    assert!(matches!(
        session.start("post an alert").await.unwrap(),
        AgentOutcome::AwaitingApproval { .. }
    ));
    match session.approve().await.unwrap() {
        AgentOutcome::Responded { audit, .. } => {
            assert!(
                audit
                    .iter()
                    .any(|r| r.tool == "mcp:weather" && r.decision == "executed_after_approval")
            );
        }
        other => panic!("expected Responded, got {other:?}"),
    }
}

#[tokio::test]
async fn mcp_and_fs_tools_coexist_in_one_session() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("notes.txt"), "hi").unwrap();
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "mcp:weather:get_forecast", r#"{}"#),
        AssistantTurn::message("Done."),
    ]);
    // Register an fs tool too, to prove both route through the composite.
    let mut registry = registry_with_mcp().await;
    registry.register(agent_runtime::ToolSpec {
        function_name: "list_files".into(),
        tool: "fs".into(),
        action: "list".into(),
        description: "List files".into(),
        capability: Some(ConnectorCapability::read_only()),
        uses_workspace: false,
        parameters_schema: json!({"type":"object"}),
    });
    let schema = registry.schema();
    let names: Vec<&str> = schema
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"mcp:weather:get_forecast"));
    assert!(names.contains(&"list_files"));

    let mut session = AgentSession::new(model, registry, composite(ws.path()));
    assert!(matches!(
        session.start("forecast").await.unwrap(),
        AgentOutcome::Responded { .. }
    ));
}
