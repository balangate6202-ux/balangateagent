//! The host's compile-time tool registry — the five fs/shell tools the agent-host
//! exposes. Lifted out of `main.rs` into the lib so the SP-A Spine wiring
//! (`spine::catalog`) can map the SAME registry into security metadata and the
//! six-scope authorization context, and so it is reusable by the future IPC path
//! (plan boundary B1). `main.rs` builds its `AgentSession` from this same builder.

use agent_core::ConnectorCapability;
use agent_runtime::{ToolRegistry, ToolSpec};
use serde_json::json;

/// Build the agent-host tool registry rooted at `root`. This is the host's
/// compile-time/system-config allowed tool set (the `system_tools` scope basis in
/// `spine::catalog::build_resolution_context`).
pub fn build_registry(root: &str) -> ToolRegistry {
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
