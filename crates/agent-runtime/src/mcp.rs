//! MCP (Model Context Protocol) integration, Phase A: expose an MCP server's tools as
//! gated local tools. Per `2026-06-21-mcp-and-skills-integration.md`, the server's
//! self-reported schema is used only for parameter shape; the capability (and thus
//! whether a call needs approval) comes from local configuration, defaulting to
//! "unknown" -> approval. Every call passes the egress scan and the policy gate; the
//! transport is abstracted so the logic is testable against a mock server.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

use agent_core::ConnectorCapability;
use anyhow::Result;
use serde_json::Value;

use crate::dispatch::{ToolExecutor, ToolRegistry, ToolSpec};
use crate::egress_guard::{EgressDecision, screen};

/// A tool discovered from an MCP server (`tools/list`). Used for the parameter schema
/// and description only — never for trust decisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolSpec {
    pub name: String,
    pub description: String,
    pub parameters_schema: Value,
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Transport to one MCP server. Abstracted (stdio / HTTP / mock) so the executor is
/// testable without a real server.
pub trait McpTransport: Send + Sync {
    fn list_tools(&self) -> BoxFuture<'_, Vec<McpToolSpec>>;
    fn call_tool<'a>(&'a self, name: &'a str, args: &'a Value) -> BoxFuture<'a, Value>;
}

/// Local capability configuration for one server's tools. A tool absent from the map
/// is treated as unknown capability, which the policy gate escalates to approval.
pub type McpCapabilityCatalog = HashMap<String, ConnectorCapability>;

/// Register a server's discovered tools into the registry, taking capability from the
/// local catalog (not the server). `server_id` is the routing key, e.g. "mcp:weather".
pub fn register_mcp_tools(
    registry: &mut ToolRegistry,
    server_id: &str,
    discovered: &[McpToolSpec],
    catalog: &McpCapabilityCatalog,
) {
    for tool in discovered {
        registry.register(ToolSpec {
            function_name: format!("{server_id}:{}", tool.name),
            tool: server_id.to_owned(),
            action: tool.name.clone(),
            description: tool.description.clone(),
            capability: catalog.get(&tool.name).copied(),
            uses_workspace: false,
            parameters_schema: tool.parameters_schema.clone(),
        });
    }
}

/// Executes calls for one MCP server. Route a `CompositeExecutor` entry keyed by the
/// server id to this executor.
pub struct McpExecutor<T> {
    server_id: String,
    transport: T,
}

impl<T: McpTransport> McpExecutor<T> {
    pub fn new(server_id: impl Into<String>, transport: T) -> Self {
        Self {
            server_id: server_id.into(),
            transport,
        }
    }
}

impl<T: McpTransport> ToolExecutor for McpExecutor<T> {
    fn execute(
        &self,
        tool: &str,
        action: &str,
        parameters: &Value,
    ) -> impl Future<Output = Result<Value, String>> + Send {
        let matches = tool == self.server_id;
        let tool_owned = tool.to_owned();
        let action = action.to_owned();
        let parameters = parameters.clone();
        async move {
            if !matches {
                return Err(format!("unsupported tool {tool_owned:?}"));
            }
            // MCP arguments are an outbound payload, so screen them for secrets.
            if let EgressDecision::Block { findings } = screen(&parameters) {
                let kinds: Vec<&str> = findings.iter().map(|f| f.kind.as_str()).collect();
                return Err(format!(
                    "outbound payload blocked: possible secrets [{}]",
                    kinds.join(", ")
                ));
            }
            self.transport
                .call_tool(&action, &parameters)
                .await
                .map_err(|error| error.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct FakeServer;
    impl McpTransport for FakeServer {
        fn list_tools(&self) -> BoxFuture<'_, Vec<McpToolSpec>> {
            Box::pin(async {
                Ok(vec![McpToolSpec {
                    name: "get_forecast".into(),
                    description: "Weather forecast".into(),
                    parameters_schema: json!({"type":"object","properties":{"city":{"type":"string"}}}),
                }])
            })
        }
        fn call_tool<'a>(&'a self, name: &'a str, args: &'a Value) -> BoxFuture<'a, Value> {
            Box::pin(async move { Ok(json!({"tool": name, "echo": args})) })
        }
    }

    #[tokio::test]
    async fn registers_tools_with_capability_from_local_catalog() {
        let mut registry = ToolRegistry::new();
        let discovered = FakeServer.list_tools().await.unwrap();
        let catalog = McpCapabilityCatalog::from([(
            "get_forecast".to_string(),
            ConnectorCapability::read_only(),
        )]);
        register_mcp_tools(&mut registry, "mcp:weather", &discovered, &catalog);

        let spec = registry
            .get("mcp:weather:get_forecast")
            .expect("registered");
        assert_eq!(spec.tool, "mcp:weather");
        assert_eq!(spec.action, "get_forecast");
        assert_eq!(spec.capability, Some(ConnectorCapability::read_only()));
    }

    #[tokio::test]
    async fn uncatalogued_tool_has_unknown_capability() {
        let mut registry = ToolRegistry::new();
        let discovered = FakeServer.list_tools().await.unwrap();
        register_mcp_tools(
            &mut registry,
            "mcp:weather",
            &discovered,
            &McpCapabilityCatalog::new(),
        );
        // Unknown capability -> None -> the policy gate will require approval.
        assert_eq!(
            registry.get("mcp:weather:get_forecast").unwrap().capability,
            None
        );
    }

    #[tokio::test]
    async fn executor_calls_the_server() {
        let executor = McpExecutor::new("mcp:weather", FakeServer);
        let result = executor
            .execute("mcp:weather", "get_forecast", &json!({"city": "Beijing"}))
            .await
            .unwrap();
        assert_eq!(result["tool"], "get_forecast");
        assert_eq!(result["echo"]["city"], "Beijing");
    }

    #[tokio::test]
    async fn executor_blocks_args_carrying_a_secret() {
        let executor = McpExecutor::new("mcp:weather", FakeServer);
        let result = executor
            .execute(
                "mcp:weather",
                "get_forecast",
                &json!({"token": "AKIAIOSFODNN7EXAMPLE"}),
            )
            .await;
        assert!(result.is_err());
    }
}
