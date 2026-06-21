//! An async tool executor that runs an n8n workflow when the model calls the gated
//! `n8n.trigger` tool. Triggering a workflow is an external side effect, so the tool
//! must be registered with `has_external_side_effect: true`, which makes the policy
//! gate require an L3 approval before this executor is ever reached.
//!
//! Parameters: `{ "workflow_id": "<id>", "params": { ... } }`. The client validates
//! `params` against the workflow's versioned local contract before sending anything.

use n8n_client::{N8nClient, N8nTransport};
use serde_json::{Value, json};

use crate::dispatch::ToolExecutor;
use crate::egress_guard::{EgressDecision, screen};

pub struct N8nExecutor<T> {
    client: N8nClient<T>,
    task_id: String,
}

impl<T: N8nTransport> N8nExecutor<T> {
    pub fn new(client: N8nClient<T>, task_id: impl Into<String>) -> Self {
        Self {
            client,
            task_id: task_id.into(),
        }
    }
}

impl<T: N8nTransport + Send + Sync> ToolExecutor for N8nExecutor<T> {
    fn execute(
        &self,
        tool: &str,
        action: &str,
        parameters: &Value,
    ) -> impl std::future::Future<Output = Result<Value, String>> + Send {
        let known = tool == "n8n" && action == "trigger";
        let workflow_id = parameters
            .get("workflow_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let params = parameters
            .get("params")
            .cloned()
            .unwrap_or_else(|| json!({}));

        async move {
            if !known {
                return Err(format!("unsupported tool action {tool}.{action}"));
            }
            // Content-level egress scan: never send a workflow payload that carries a
            // secret, regardless of prior approval (path rules are not the only defense).
            if let EgressDecision::Block { findings } = screen(&params) {
                let kinds: Vec<&str> = findings.iter().map(|f| f.kind.as_str()).collect();
                return Err(format!(
                    "outbound payload blocked: possible secrets [{}]",
                    kinds.join(", ")
                ));
            }
            let workflow_id = workflow_id.ok_or("missing string parameter \"workflow_id\"")?;
            let handle = self
                .client
                .trigger(&workflow_id, params, &self.task_id)
                .await
                .map_err(|error| error.to_string())?;
            Ok(json!({
                "execution_id": handle.execution_id,
                "parent_task_id": handle.parent_task_id,
            }))
        }
    }
}
