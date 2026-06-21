//! Client for a local n8n service. It triggers approved workflows, associates each
//! execution with its parent agent task, and reports execution status.
//!
//! The agent may propose workflow parameters, but they are validated against a
//! versioned local contract before anything is sent — n8n is not assumed to expose a
//! stable universal runtime schema for every node. The HTTP transport is abstracted
//! behind a trait so the client logic is testable without a running n8n instance.
//! Starting a workflow is an external side effect and must be gated by the agent's
//! policy layer (an L3 approval) before this client is invoked.

use std::collections::HashMap;
use std::future::Future;

use anyhow::{Result, anyhow};
use secret_store::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A versioned local description of one workflow's accepted parameters, generated
/// from an approved workflow definition rather than trusted from the model.
#[derive(Debug, Clone)]
pub struct WorkflowContract {
    pub workflow_id: String,
    pub version: u32,
    pub required_params: Vec<String>,
    pub optional_params: Vec<String>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ContractError {
    #[error("parameters must be a JSON object")]
    NotObject,
    #[error("missing required parameter {0:?}")]
    MissingParam(String),
    #[error("parameter {0:?} is not part of the workflow contract")]
    UnknownParam(String),
}

impl WorkflowContract {
    pub fn validate(&self, parameters: &Value) -> Result<(), ContractError> {
        let object = parameters.as_object().ok_or(ContractError::NotObject)?;
        for required in &self.required_params {
            if !object.contains_key(required) {
                return Err(ContractError::MissingParam(required.clone()));
            }
        }
        for key in object.keys() {
            let allowed = self.required_params.iter().any(|p| p == key)
                || self.optional_params.iter().any(|p| p == key);
            if !allowed {
                return Err(ContractError::UnknownParam(key.clone()));
            }
        }
        Ok(())
    }
}

/// A started workflow execution, linked back to the agent task that requested it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionHandle {
    pub execution_id: String,
    pub parent_task_id: String,
}

/// The status of a workflow execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionStatus {
    Running,
    Success,
    Error {
        node: Option<String>,
        message: String,
    },
}

/// The HTTP transport the client uses. Abstracted so client logic is testable.
pub trait N8nTransport {
    fn post_json(&self, path: String, body: Value) -> impl Future<Output = Result<Value>> + Send;
    fn get_json(&self, path: String) -> impl Future<Output = Result<Value>> + Send;
}

/// Triggers and observes workflows over a transport, enforcing local contracts.
pub struct N8nClient<T> {
    transport: T,
    contracts: HashMap<String, WorkflowContract>,
}

impl<T: N8nTransport> N8nClient<T> {
    pub fn new(transport: T, contracts: Vec<WorkflowContract>) -> Self {
        Self {
            transport,
            contracts: contracts
                .into_iter()
                .map(|c| (c.workflow_id.clone(), c))
                .collect(),
        }
    }

    /// Validate parameters against the local contract, trigger the workflow, and
    /// associate the resulting execution with `parent_task_id`.
    pub async fn trigger(
        &self,
        workflow_id: &str,
        parameters: Value,
        parent_task_id: &str,
    ) -> Result<ExecutionHandle> {
        let contract = self
            .contracts
            .get(workflow_id)
            .ok_or_else(|| anyhow!("no local contract for workflow {workflow_id:?}"))?;
        contract.validate(&parameters)?;

        let response = self
            .transport
            .post_json(format!("/webhook/{workflow_id}"), parameters)
            .await?;
        let execution_id = response
            .get("executionId")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("n8n response did not include an executionId"))?
            .to_owned();

        Ok(ExecutionHandle {
            execution_id,
            parent_task_id: parent_task_id.to_owned(),
        })
    }

    /// Fetch the current status of an execution.
    pub async fn status(&self, execution_id: &str) -> Result<ExecutionStatus> {
        let response = self
            .transport
            .get_json(format!("/api/v1/executions/{execution_id}"))
            .await?;
        Ok(parse_status(&response))
    }
}

fn parse_status(response: &Value) -> ExecutionStatus {
    let finished = response
        .get("finished")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !finished {
        return ExecutionStatus::Running;
    }
    match response.get("status").and_then(Value::as_str) {
        Some("success") => ExecutionStatus::Success,
        _ => ExecutionStatus::Error {
            node: response
                .pointer("/error/node")
                .and_then(Value::as_str)
                .map(str::to_owned),
            message: response
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("workflow execution failed")
                .to_owned(),
        },
    }
}

/// HTTP transport against a local n8n base URL, with an optional API key header. The
/// key is held as a `SecretString` so it cannot leak through `Debug`/logs; it is only
/// revealed when set on the request header.
pub struct HttpTransport {
    client: reqwest::Client,
    base_url: String,
    api_key: Option<SecretString>,
}

impl HttpTransport {
    pub fn new(base_url: impl Into<String>, api_key: Option<SecretString>) -> Self {
        Self {
            client: reqwest::Client::new(),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            api_key,
        }
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let builder = self
            .client
            .request(method, format!("{}{path}", self.base_url));
        match &self.api_key {
            Some(key) => builder.header("X-N8N-API-KEY", key.expose()),
            None => builder,
        }
    }
}

impl N8nTransport for HttpTransport {
    fn post_json(&self, path: String, body: Value) -> impl Future<Output = Result<Value>> + Send {
        let request = self.request(reqwest::Method::POST, &path).json(&body);
        async move {
            let response = request.send().await?;
            if !response.status().is_success() {
                let status = response.status();
                return Err(anyhow!("n8n returned HTTP {status} for POST {path}"));
            }
            Ok(response.json::<Value>().await?)
        }
    }

    fn get_json(&self, path: String) -> impl Future<Output = Result<Value>> + Send {
        let request = self.request(reqwest::Method::GET, &path);
        async move {
            let response = request.send().await?;
            if !response.status().is_success() {
                let status = response.status();
                return Err(anyhow!("n8n returned HTTP {status} for GET {path}"));
            }
            Ok(response.json::<Value>().await?)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn contract() -> WorkflowContract {
        WorkflowContract {
            workflow_id: "deploy".into(),
            version: 1,
            required_params: vec!["target".into()],
            optional_params: vec!["dry_run".into()],
        }
    }

    #[test]
    fn contract_accepts_required_and_optional_params() {
        assert!(
            contract()
                .validate(&serde_json::json!({"target": "prod", "dry_run": true}))
                .is_ok()
        );
    }

    #[test]
    fn contract_rejects_missing_required_and_unknown_params() {
        assert_eq!(
            contract().validate(&serde_json::json!({"dry_run": true})),
            Err(ContractError::MissingParam("target".into()))
        );
        assert_eq!(
            contract().validate(&serde_json::json!({"target": "prod", "rm": "-rf"})),
            Err(ContractError::UnknownParam("rm".into()))
        );
    }

    #[test]
    fn parse_status_maps_running_success_and_error() {
        assert_eq!(
            parse_status(&serde_json::json!({"finished": false})),
            ExecutionStatus::Running
        );
        assert_eq!(
            parse_status(&serde_json::json!({"finished": true, "status": "success"})),
            ExecutionStatus::Success
        );
        assert_eq!(
            parse_status(&serde_json::json!({
                "finished": true, "status": "error",
                "error": {"node": "HTTP Request", "message": "boom"}
            })),
            ExecutionStatus::Error {
                node: Some("HTTP Request".into()),
                message: "boom".into()
            }
        );
    }

    #[derive(Default)]
    struct FakeTransport {
        posts: Mutex<Vec<(String, Value)>>,
    }

    impl N8nTransport for FakeTransport {
        fn post_json(
            &self,
            path: String,
            body: Value,
        ) -> impl Future<Output = Result<Value>> + Send {
            self.posts.lock().unwrap().push((path, body));
            async move { Ok(serde_json::json!({"executionId": "exec-42"})) }
        }
        fn get_json(&self, _path: String) -> impl Future<Output = Result<Value>> + Send {
            async move { Ok(serde_json::json!({"finished": true, "status": "success"})) }
        }
    }

    #[tokio::test]
    async fn trigger_validates_then_posts_and_links_the_task() {
        let client = N8nClient::new(FakeTransport::default(), vec![contract()]);
        let handle = client
            .trigger("deploy", serde_json::json!({"target": "prod"}), "task-7")
            .await
            .unwrap();
        assert_eq!(handle.execution_id, "exec-42");
        assert_eq!(handle.parent_task_id, "task-7");
    }

    #[tokio::test]
    async fn trigger_rejects_an_unknown_workflow_before_any_request() {
        let transport = FakeTransport::default();
        let client = N8nClient::new(transport, vec![contract()]);
        let result = client
            .trigger("rm_rf", serde_json::json!({"target": "prod"}), "task-7")
            .await;
        assert!(result.is_err());
        // nothing was sent
        assert!(client.transport.posts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn trigger_rejects_invalid_params_before_any_request() {
        let client = N8nClient::new(FakeTransport::default(), vec![contract()]);
        let result = client
            .trigger("deploy", serde_json::json!({"oops": 1}), "task-7")
            .await;
        assert!(result.is_err());
        assert!(client.transport.posts.lock().unwrap().is_empty());
    }
}
