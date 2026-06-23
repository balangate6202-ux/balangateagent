//! Real stdio MCP transport against a minimal JSON-RPC stub server (spawned as a child
//! process), exercising the initialize handshake, tools/list, and tools/call.

use agent_runtime::{McpTransport, StdioMcpTransport};
use std::io::Write;

const STUB: &str = r#"
import sys, json

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

while True:
    line = sys.stdin.readline()
    if not line:
        break
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "serverInfo": {"name": "stub", "version": "0"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "echo", "description": "echo back",
             "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}]}})
    elif method == "tools/call":
        params = msg.get("params", {})
        name = params.get("name", "")
        args = params.get("arguments", {})
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "content": [{"type": "text", "text": "echo:" + str(args.get("text", ""))}]}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "not found"}})
"#;

fn write_stub() -> tempfile::NamedTempFile {
    let mut file = tempfile::Builder::new().suffix(".py").tempfile().unwrap();
    file.write_all(STUB.as_bytes()).unwrap();
    file.flush().unwrap();
    file
}

#[tokio::test]
async fn stdio_transport_handshakes_lists_and_calls_tools() {
    let stub = write_stub();
    let path = stub.path().to_str().unwrap();

    // `python -u` for unbuffered stdio; the stub speaks newline-delimited JSON-RPC.
    let transport = match StdioMcpTransport::connect("python", &["-u", path]).await {
        Ok(transport) => transport,
        Err(error) => panic!("could not start the python MCP stub ({error}); python required"),
    };

    let tools = transport.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");
    assert_eq!(tools[0].parameters_schema["type"], "object");

    let result = transport
        .call_tool("echo", &serde_json::json!({"text": "hello"}))
        .await
        .unwrap();
    let text = result["content"][0]["text"].as_str().unwrap();
    assert_eq!(text, "echo:hello");
}
