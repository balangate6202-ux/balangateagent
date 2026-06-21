//! A composite executor that routes each tool call by its `tool` field to one of
//! several registered executors, so a single session can use filesystem, web-search,
//! shell, n8n, and MCP tools at once. The async `ToolExecutor` trait uses
//! return-position `impl Future` (not object-safe), so a small boxed-future bridge
//! (`DynToolExecutor`) lets heterogeneous executors live behind one router. The router
//! itself implements `ToolExecutor`, so it plugs into `AgentSession` unchanged.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

use serde_json::Value;

use crate::dispatch::ToolExecutor;

type BoxToolFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>>;

/// Object-safe bridge over `ToolExecutor`, implemented for every executor.
pub trait DynToolExecutor: Send + Sync {
    fn execute_dyn<'a>(
        &'a self,
        tool: &'a str,
        action: &'a str,
        parameters: &'a Value,
    ) -> BoxToolFuture<'a>;
}

impl<T: ToolExecutor + Send + Sync> DynToolExecutor for T {
    fn execute_dyn<'a>(
        &'a self,
        tool: &'a str,
        action: &'a str,
        parameters: &'a Value,
    ) -> BoxToolFuture<'a> {
        Box::pin(self.execute(tool, action, parameters))
    }
}

/// Routes tool calls by `tool` name to the matching executor.
#[derive(Default)]
pub struct CompositeExecutor {
    by_tool: HashMap<String, Box<dyn DynToolExecutor>>,
}

impl CompositeExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register the executor that handles a given `tool` name (e.g. "fs", "web",
    /// "shell", "n8n", or an MCP server id like "mcp:weather").
    pub fn route(
        mut self,
        tool: impl Into<String>,
        executor: impl ToolExecutor + Send + Sync + 'static,
    ) -> Self {
        self.by_tool.insert(tool.into(), Box::new(executor));
        self
    }
}

impl ToolExecutor for CompositeExecutor {
    fn execute(
        &self,
        tool: &str,
        action: &str,
        parameters: &Value,
    ) -> impl Future<Output = Result<Value, String>> + Send {
        async move {
            match self.by_tool.get(tool) {
                Some(executor) => executor.execute_dyn(tool, action, parameters).await,
                None => Err(format!("no executor registered for tool {tool:?}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WorkspaceExecutor;
    use serde_json::json;

    struct Tagged(&'static str);
    impl ToolExecutor for Tagged {
        fn execute(
            &self,
            _tool: &str,
            _action: &str,
            _parameters: &Value,
        ) -> impl Future<Output = Result<Value, String>> + Send {
            let tag = self.0;
            std::future::ready(Ok(json!({ "handler": tag })))
        }
    }

    #[tokio::test]
    async fn routes_by_tool_name() {
        let composite = CompositeExecutor::new()
            .route("alpha", Tagged("a"))
            .route("beta", Tagged("b"));
        let a = composite.execute("alpha", "x", &json!({})).await.unwrap();
        let b = composite.execute("beta", "x", &json!({})).await.unwrap();
        assert_eq!(a["handler"], "a");
        assert_eq!(b["handler"], "b");
    }

    #[tokio::test]
    async fn unrouted_tool_is_an_error() {
        let composite = CompositeExecutor::new().route("alpha", Tagged("a"));
        assert!(composite.execute("missing", "x", &json!({})).await.is_err());
    }

    #[tokio::test]
    async fn hosts_a_real_executor() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("a.rs"), "x").unwrap();
        let composite =
            CompositeExecutor::new().route("fs", WorkspaceExecutor::new(ws.path()).unwrap());
        let listed = composite.execute("fs", "list", &json!({})).await.unwrap();
        assert_eq!(listed["files"], json!(["a.rs"]));
    }
}
