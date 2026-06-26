//! McpToolAdapter: wraps a connected MCP server and exposes it as a ToolAdapter (spec D.8).
//! Execution is still handled by the existing McpExecutor; this adapter only handles discovery.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::mcp::{McpTransport, StdioMcpTransport};
use crate::tool_adapter::{DiscoveredTool, ToolAdapter};

pub(crate) fn namespaced(server_id: &str, tool: &str) -> String {
    format!("{server_id}/{tool}")
}

pub struct McpToolAdapter {
    server_id: String,
    transport: Arc<StdioMcpTransport>,
}

impl McpToolAdapter {
    pub fn new(server_id: impl Into<String>, transport: Arc<StdioMcpTransport>) -> Self {
        Self { server_id: server_id.into(), transport }
    }
}

impl ToolAdapter for McpToolAdapter {
    fn id(&self) -> &str {
        &self.server_id
    }

    fn discover(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<DiscoveredTool>, String>> + Send + '_>> {
        Box::pin(async move {
            let tools = self.transport.list_tools().await.map_err(|e| e.to_string())?;
            Ok(tools
                .into_iter()
                .map(|t| DiscoveredTool {
                    function_name: namespaced(&self.server_id, &t.name),
                    description: t.description,
                    parameters_schema: t.parameters_schema,
                })
                .collect())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespaces_tool_names_under_server_id() {
        assert_eq!(namespaced("mcp:pg", "pg_query"), "mcp:pg/pg_query");
    }
}
