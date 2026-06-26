//! MCP (Model Context Protocol) integration, Phase A: expose an MCP server's tools as
//! gated local tools. Per `2026-06-21-mcp-and-skills-integration.md`, the server's
//! self-reported schema is used only for parameter shape; the capability (and thus
//! whether a call needs approval) comes from local configuration, defaulting to
//! "unknown" -> approval. Every call passes the egress scan and the policy gate; the
//! transport is abstracted so the logic is testable against a mock server.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

use agent_core::ConnectorCapability;
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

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

/// Share one transport across callers (e.g. a long-lived stdio server reused by every
/// per-request session) by holding it in an `Arc`.
impl<T: McpTransport + ?Sized> McpTransport for std::sync::Arc<T> {
    fn list_tools(&self) -> BoxFuture<'_, Vec<McpToolSpec>> {
        (**self).list_tools()
    }
    fn call_tool<'a>(&'a self, name: &'a str, args: &'a Value) -> BoxFuture<'a, Value> {
        (**self).call_tool(name, args)
    }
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

/// A real MCP transport over a child process's stdio, speaking newline-delimited
/// JSON-RPC 2.0. It performs the `initialize` handshake on connect, then serves
/// `tools/list` and `tools/call`. The connection is serialized behind a mutex so
/// request/response ids correlate without a separate dispatcher.
pub struct StdioMcpTransport {
    conn: Mutex<Connection>,
    next_id: AtomicU64,
}

struct Connection {
    // Kept so the child is killed on drop; not read directly.
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl StdioMcpTransport {
    /// Spawn the MCP server `command args...` and complete the initialize handshake.
    pub async fn connect(command: &str, args: &[&str]) -> Result<Self> {
        let mut builder = Command::new(command);
        builder
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        // No console window for the spawned MCP server (e.g. python is a console subsystem exe).
        #[cfg(windows)]
        builder.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = builder.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("child has no stdin"))?;
        let stdout = BufReader::new(
            child
                .stdout
                .take()
                .ok_or_else(|| anyhow!("child has no stdout"))?,
        );
        let transport = Self {
            conn: Mutex::new(Connection {
                _child: child,
                stdin,
                stdout,
            }),
            next_id: AtomicU64::new(1),
        };
        transport.initialize().await?;
        Ok(transport)
    }

    async fn initialize(&self) -> Result<()> {
        self.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "desktop-agent", "version": "0.1.0"}
            }),
        )
        .await?;
        // The `initialized` notification carries no id and expects no response.
        let mut conn = self.conn.lock().await;
        write_line(
            &mut conn.stdin,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await
    }

    /// Send a JSON-RPC request and read replies until the matching id, returning its
    /// `result` (or erroring on a JSON-RPC `error`).
    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut conn = self.conn.lock().await;
        write_line(
            &mut conn.stdin,
            &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
        )
        .await?;

        let mut line = String::new();
        loop {
            line.clear();
            if conn.stdout.read_line(&mut line).await? == 0 {
                bail!("mcp server closed the connection");
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let message: Value = serde_json::from_str(trimmed)?;
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue; // a notification or another id; ignore
            }
            if let Some(error) = message.get("error") {
                bail!("mcp server error: {error}");
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

async fn write_line(stdin: &mut ChildStdin, message: &Value) -> Result<()> {
    stdin.write_all(message.to_string().as_bytes()).await?;
    stdin.write_all(b"\n").await?;
    stdin.flush().await?;
    Ok(())
}

impl McpTransport for StdioMcpTransport {
    fn list_tools(&self) -> BoxFuture<'_, Vec<McpToolSpec>> {
        Box::pin(async move {
            let result = self.request("tools/list", json!({})).await?;
            Ok(parse_tool_list(&result))
        })
    }

    fn call_tool<'a>(&'a self, name: &'a str, args: &'a Value) -> BoxFuture<'a, Value> {
        Box::pin(async move {
            self.request("tools/call", json!({"name": name, "arguments": args}))
                .await
        })
    }
}

/// A real MCP transport over Streamable HTTP: each JSON-RPC message is POSTed to one
/// endpoint, and the reply is read either as a plain `application/json` body or as an
/// SSE (`text/event-stream`) `data:` frame. Like the stdio transport, it performs the
/// `initialize` handshake on connect; capability still comes from the local catalog, and
/// callers still pass through the egress scan and policy gate.
pub struct HttpMcpTransport {
    client: reqwest::Client,
    url: String,
    next_id: AtomicU64,
}

impl HttpMcpTransport {
    /// Point at the server's MCP endpoint URL and complete the initialize handshake.
    pub async fn connect(url: impl Into<String>) -> Result<Self> {
        let transport = Self {
            client: reqwest::Client::new(),
            url: url.into(),
            next_id: AtomicU64::new(1),
        };
        transport.initialize().await?;
        Ok(transport)
    }

    async fn initialize(&self) -> Result<()> {
        self.request(
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "desktop-agent", "version": "0.1.0"}
            }),
        )
        .await?;
        // The `initialized` notification carries no id and expects no result body.
        self.client
            .post(&self.url)
            .header("content-type", "application/json")
            .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .send()
            .await?;
        Ok(())
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let response = self
            .client
            .post(&self.url)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .send()
            .await?;
        if !response.status().is_success() {
            bail!("mcp http error: status {}", response.status());
        }
        let body = response.text().await?;
        let message = parse_jsonrpc_body(&body)?;
        if let Some(error) = message.get("error") {
            bail!("mcp server error: {error}");
        }
        Ok(message.get("result").cloned().unwrap_or(Value::Null))
    }
}

/// Extract a single JSON-RPC object from an HTTP body that is either plain JSON or an
/// SSE stream whose `data:` lines carry the JSON. The last `data:` payload that parses as
/// an object with an `id` is the response.
fn parse_jsonrpc_body(body: &str) -> Result<Value> {
    let trimmed = body.trim_start();
    if trimmed.starts_with('{') {
        return Ok(serde_json::from_str(trimmed)?);
    }
    let mut last: Option<Value> = None;
    for line in body.lines() {
        if let Some(data) = line.strip_prefix("data:") {
            if let Ok(value) = serde_json::from_str::<Value>(data.trim()) {
                last = Some(value);
            }
        }
    }
    last.ok_or_else(|| anyhow!("no JSON-RPC payload in MCP HTTP response"))
}

impl McpTransport for HttpMcpTransport {
    fn list_tools(&self) -> BoxFuture<'_, Vec<McpToolSpec>> {
        Box::pin(async move {
            let result = self.request("tools/list", json!({})).await?;
            Ok(parse_tool_list(&result))
        })
    }

    fn call_tool<'a>(&'a self, name: &'a str, args: &'a Value) -> BoxFuture<'a, Value> {
        Box::pin(async move {
            self.request("tools/call", json!({"name": name, "arguments": args}))
                .await
        })
    }
}

/// Map a `tools/list` result onto our tool specs. MCP names the input schema
/// `inputSchema`; we surface it as the parameter schema.
fn parse_tool_list(result: &Value) -> Vec<McpToolSpec> {
    result
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .map(|tool| McpToolSpec {
                    name: string_field(tool, "name"),
                    description: string_field(tool, "description"),
                    parameters_schema: tool
                        .get("inputSchema")
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object"})),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn string_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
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

    #[test]
    fn parses_a_plain_json_rpc_body() {
        let body = r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#;
        let message = parse_jsonrpc_body(body).unwrap();
        assert_eq!(message["result"]["ok"], true);
    }

    #[test]
    fn parses_an_sse_framed_json_rpc_body() {
        let body =
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\n";
        let message = parse_jsonrpc_body(body).unwrap();
        assert_eq!(message["result"]["ok"], true);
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
