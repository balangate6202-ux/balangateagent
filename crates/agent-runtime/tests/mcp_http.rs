//! Real Streamable-HTTP MCP transport against a minimal JSON-RPC stub HTTP server
//! (spawned as a child process), exercising the initialize handshake, tools/list (plain
//! JSON), and tools/call (returned as an SSE `text/event-stream` frame).

use agent_runtime::{HttpMcpTransport, McpTransport};
use std::io::Write;

const STUB: &str = r#"
import sys, json
from http.server import BaseHTTPRequestHandler, HTTPServer

class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass
    def do_POST(self):
        n = int(self.headers.get("Content-Length", 0))
        msg = json.loads(self.rfile.read(n) or b"{}")
        mid = msg.get("id")
        method = msg.get("method")
        if method == "notifications/initialized":
            self.send_response(202)
            self.end_headers()
            return
        if method == "initialize":
            self._json({"jsonrpc": "2.0", "id": mid, "result": {
                "protocolVersion": "2024-11-05", "capabilities": {},
                "serverInfo": {"name": "stub", "version": "0"}}})
        elif method == "tools/list":
            self._json({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
                {"name": "echo", "description": "echo back",
                 "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}]}})
        elif method == "tools/call":
            args = msg.get("params", {}).get("arguments", {})
            # Return the result as an SSE frame to exercise the text/event-stream path.
            self._sse({"jsonrpc": "2.0", "id": mid, "result": {
                "content": [{"type": "text", "text": "echo:" + str(args.get("text", ""))}]}})
        else:
            self._json({"jsonrpc": "2.0", "id": mid,
                        "error": {"code": -32601, "message": "not found"}})
    def _send(self, ctype, data):
        self.send_response(200)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)
    def _json(self, obj):
        self._send("application/json", json.dumps(obj).encode())
    def _sse(self, obj):
        self._send("text/event-stream", ("data: " + json.dumps(obj) + "\n\n").encode())

HTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
"#;

fn write_stub() -> tempfile::NamedTempFile {
    let mut file = tempfile::Builder::new().suffix(".py").tempfile().unwrap();
    file.write_all(STUB.as_bytes()).unwrap();
    file.flush().unwrap();
    file
}

/// Bind to :0 to claim a free port, then release it for the stub to take.
fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

#[tokio::test]
async fn http_transport_handshakes_lists_and_calls_tools() {
    let stub = write_stub();
    let port = free_port();
    let mut child = match tokio::process::Command::new("python")
        .args(["-u", stub.path().to_str().unwrap(), &port.to_string()])
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => panic!("could not start the python MCP HTTP stub ({error}); python required"),
    };

    let url = format!("http://127.0.0.1:{port}/mcp");

    // Retry connect until the stub's HTTP server is accepting (and the handshake passes).
    let transport = {
        let mut attempt = 0;
        loop {
            match HttpMcpTransport::connect(&url).await {
                Ok(transport) => break transport,
                Err(_) if attempt < 50 => {
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(error) => {
                    let _ = child.kill().await;
                    panic!("MCP HTTP stub never became ready: {error}");
                }
            }
        }
    };

    let tools = transport.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "echo");
    assert_eq!(tools[0].parameters_schema["type"], "object");

    let result = transport
        .call_tool("echo", &serde_json::json!({"text": "hello"}))
        .await
        .unwrap();
    assert_eq!(result["content"][0]["text"].as_str().unwrap(), "echo:hello");

    let _ = child.kill().await;
}
