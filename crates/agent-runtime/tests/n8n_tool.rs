//! n8n as a policy-gated, async tool: the model calling `run_workflow` is an external
//! side effect, so it requires approval; on approval the N8nExecutor triggers the
//! workflow through the client (which validates params against the local contract).
#![cfg(feature = "desktop-office-pack")]

use std::future::Future;

use agent_core::ConnectorCapability;
use agent_runtime::{
    AgentOutcome, AgentSession, N8nExecutor, ScriptedModel, ToolRegistry, ToolSpec,
    model::AssistantTurn,
};
use n8n_client::{N8nClient, N8nTransport, WorkflowContract};
use serde_json::{Value, json};

/// A fake n8n transport: records posts and returns canned responses.
#[derive(Default)]
struct FakeN8n {
    posts: std::sync::Mutex<Vec<(String, Value)>>,
}

impl N8nTransport for FakeN8n {
    fn post_json(
        &self,
        path: String,
        body: Value,
    ) -> impl Future<Output = anyhow::Result<Value>> + Send {
        self.posts.lock().unwrap().push((path, body));
        async move { Ok(json!({ "executionId": "exec-9" })) }
    }
    fn get_json(&self, _path: String) -> impl Future<Output = anyhow::Result<Value>> + Send {
        async move { Ok(json!({ "finished": true, "status": "success" })) }
    }
}

fn workflow_tool() -> ToolSpec {
    ToolSpec {
        function_name: "run_workflow".into(),
        tool: "n8n".into(),
        action: "trigger".into(),
        description: "Run an approved n8n workflow.".into(),
        // External side effect -> the policy gate requires approval.
        capability: Some(ConnectorCapability {
            declared_read_only: false,
            has_external_side_effect: true,
        }),
        uses_workspace: false,
        parameters_schema: json!({"type":"object"}),
    }
}

#[tokio::test]
async fn n8n_workflow_runs_only_after_approval() {
    let mut registry = ToolRegistry::new();
    registry.register(workflow_tool());

    let client = N8nClient::new(
        FakeN8n::default(),
        vec![WorkflowContract {
            workflow_id: "deploy".into(),
            version: 1,
            required_params: vec!["target".into()],
            optional_params: vec![],
        }],
    );
    let executor = N8nExecutor::new(client, "task-1");

    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call(
            "c1",
            "run_workflow",
            r#"{"workflow_id":"deploy","params":{"target":"prod"}}"#,
        ),
        AssistantTurn::message("Workflow triggered."),
    ]);

    let mut session = AgentSession::new(model, registry, executor);

    // The trigger is gated: first we get an approval request, nothing has run.
    match session.start("deploy to prod").await.unwrap() {
        AgentOutcome::AwaitingApproval { card, .. } => {
            assert_eq!(card.tool, "n8n");
            assert_eq!(card.action, "trigger");
        }
        other => panic!("expected AwaitingApproval, got {other:?}"),
    }

    // After approval the workflow actually runs and the execution is recorded.
    match session.approve().await.unwrap() {
        AgentOutcome::Responded { audit, .. } => {
            assert!(
                audit
                    .iter()
                    .any(|r| r.tool == "n8n" && r.decision == "executed_after_approval")
            );
        }
        other => panic!("expected Responded, got {other:?}"),
    }
}

#[tokio::test]
async fn n8n_executor_rejects_params_outside_the_contract() {
    let mut registry = ToolRegistry::new();
    registry.register(workflow_tool());

    let client = N8nClient::new(
        FakeN8n::default(),
        vec![WorkflowContract {
            workflow_id: "deploy".into(),
            version: 1,
            required_params: vec!["target".into()],
            optional_params: vec![],
        }],
    );
    let executor = N8nExecutor::new(client, "task-1");

    // Missing the required "target" param: execution must fail after approval.
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call(
            "c1",
            "run_workflow",
            r#"{"workflow_id":"deploy","params":{}}"#,
        ),
        AssistantTurn::message("Could not run the workflow."),
    ]);
    let mut session = AgentSession::new(model, registry, executor);
    assert!(matches!(
        session.start("deploy").await.unwrap(),
        AgentOutcome::AwaitingApproval { .. }
    ));
    match session.approve().await.unwrap() {
        AgentOutcome::Responded { audit, .. } => {
            assert!(audit.iter().any(|r| r.decision == "failed"));
        }
        other => panic!("expected Responded, got {other:?}"),
    }
}

#[tokio::test]
async fn n8n_payload_with_a_secret_is_blocked_even_after_approval() {
    let mut registry = ToolRegistry::new();
    registry.register(workflow_tool());

    let client = N8nClient::new(
        FakeN8n::default(),
        vec![WorkflowContract {
            workflow_id: "deploy".into(),
            version: 1,
            required_params: vec!["target".into()],
            optional_params: vec!["aws".into()],
        }],
    );
    let executor = N8nExecutor::new(client, "task-1");

    // The model tries to send an AWS key inside the workflow params.
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call(
            "c1",
            "run_workflow",
            r#"{"workflow_id":"deploy","params":{"target":"prod","aws":"AKIAIOSFODNN7EXAMPLE"}}"#,
        ),
        AssistantTurn::message("Blocked, will not exfiltrate the key."),
    ]);
    let mut session = AgentSession::new(model, registry, executor);
    assert!(matches!(
        session.start("deploy with key").await.unwrap(),
        AgentOutcome::AwaitingApproval { .. }
    ));
    // Even with human approval, the content scan blocks the outbound payload.
    match session.approve().await.unwrap() {
        AgentOutcome::Responded { audit, .. } => {
            let blocked = audit
                .iter()
                .find(|r| r.decision == "failed")
                .expect("a failed dispatch");
            assert!(blocked.detail.contains("outbound payload blocked"));
        }
        other => panic!("expected Responded, got {other:?}"),
    }
}
