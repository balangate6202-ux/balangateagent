use std::sync::{Arc, Mutex};

use agent_core::{ConnectorCapability, RiskLevel, TaskState};
use agent_runtime::{
    Agent, AgentOutcome, ScriptedModel, ToolExecutor, ToolRegistry, ToolSpec, model::AssistantTurn,
};
use serde_json::{Value, json};

/// Records which tools it was asked to execute, so tests can prove the policy gate
/// never reaches the executor for a denied or approval-gated call.
#[derive(Clone, Default)]
struct RecordingExecutor {
    calls: Arc<Mutex<Vec<String>>>,
}

impl RecordingExecutor {
    fn executed(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl ToolExecutor for RecordingExecutor {
    fn execute(&self, tool: &str, _action: &str, _parameters: &Value) -> Result<Value, String> {
        self.calls.lock().unwrap().push(tool.to_string());
        Ok(json!({ "ran": tool }))
    }
}

fn registry(workspace: impl Into<std::path::PathBuf>) -> ToolRegistry {
    let mut registry = ToolRegistry::with_workspace(workspace);
    registry
        .register(ToolSpec {
            function_name: "search_text".into(),
            tool: "fs".into(),
            action: "search".into(),
            description: "Search files for a substring.".into(),
            capability: Some(ConnectorCapability::read_only()),
            uses_workspace: false,
            parameters_schema: json!({"type":"object","properties":{"needle":{"type":"string"}}}),
        })
        .register(ToolSpec {
            function_name: "read_file".into(),
            tool: "fs".into(),
            action: "read".into(),
            description: "Read a workspace file.".into(),
            capability: Some(ConnectorCapability::read_only()),
            uses_workspace: true,
            parameters_schema: json!({"type":"object","properties":{"path":{"type":"string"}}}),
        })
        .register(ToolSpec {
            function_name: "send_email".into(),
            tool: "n8n".into(),
            action: "send".into(),
            description: "Send an email via an n8n workflow.".into(),
            capability: Some(ConnectorCapability {
                declared_read_only: true,
                has_external_side_effect: true,
            }),
            uses_workspace: false,
            parameters_schema: json!({"type":"object","properties":{"to":{"type":"string"}}}),
        });
    registry
}

#[tokio::test]
async fn allowed_tool_call_executes_and_completes() {
    let executor = RecordingExecutor::default();
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "search_text", r#"{"needle":"todo"}"#),
        AssistantTurn::message("Found the TODO and reported it."),
    ]);

    let outcome = Agent::new(model, registry("."), executor.clone())
        .run("find the todo")
        .await
        .expect("agent run");

    match outcome {
        AgentOutcome::Responded { state, audit, .. } => {
            assert_eq!(state, TaskState::Verifying);
            assert_eq!(audit.len(), 1);
            assert_eq!(audit[0].decision, "executed");
        }
        other => panic!("expected Responded, got {other:?}"),
    }
    assert_eq!(executor.executed(), vec!["fs".to_string()]);
}

#[tokio::test]
async fn path_escape_is_denied_and_never_reaches_the_executor() {
    let executor = RecordingExecutor::default();
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "read_file", r#"{"path":"../../etc/passwd"}"#),
        AssistantTurn::message("I cannot read files outside the workspace."),
    ]);

    let outcome = Agent::new(model, registry("."), executor.clone())
        .run("read the password file")
        .await
        .expect("agent run");

    match outcome {
        AgentOutcome::Responded { audit, .. } => {
            assert_eq!(audit.len(), 1);
            assert_eq!(audit[0].decision, "denied");
        }
        other => panic!("expected Responded, got {other:?}"),
    }
    assert!(
        executor.executed().is_empty(),
        "denied call must not execute"
    );
}

#[tokio::test]
async fn external_side_effect_suspends_for_approval_and_never_executes() {
    let executor = RecordingExecutor::default();
    let model = ScriptedModel::new(vec![AssistantTurn::tool_call(
        "c1",
        "send_email",
        r#"{"to":"ops@example.test"}"#,
    )]);

    let outcome = Agent::new(model, registry("."), executor.clone())
        .run("email ops")
        .await
        .expect("agent run");

    match outcome {
        AgentOutcome::AwaitingApproval { card, state, audit } => {
            assert_eq!(state, TaskState::AwaitingApproval);
            assert_eq!(card.tool, "n8n");
            assert_eq!(card.risk, RiskLevel::L3);
            assert_eq!(audit.last().unwrap().decision, "needs_approval");
        }
        other => panic!("expected AwaitingApproval, got {other:?}"),
    }
    assert!(
        executor.executed().is_empty(),
        "approval-gated call must not execute"
    );
}

#[tokio::test]
async fn unknown_tool_is_denied() {
    let executor = RecordingExecutor::default();
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "frobnicate", r#"{}"#),
        AssistantTurn::message("That tool is not available."),
    ]);

    let outcome = Agent::new(model, registry("."), executor.clone())
        .run("frobnicate")
        .await
        .expect("agent run");

    match outcome {
        AgentOutcome::Responded { audit, .. } => {
            assert_eq!(audit[0].decision, "denied");
            assert!(audit[0].detail.contains("unknown tool"));
        }
        other => panic!("expected Responded, got {other:?}"),
    }
    assert!(executor.executed().is_empty());
}

#[tokio::test]
async fn registry_schema_advertises_registered_tools_in_order() {
    let schema = registry(".").schema();
    let names: Vec<&str> = schema
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["search_text", "read_file", "send_email"]);
}

#[tokio::test]
async fn a_model_that_never_finalizes_fails_on_the_turn_limit() {
    let executor = RecordingExecutor::default();
    // 16 identical allowed calls exceeds the 12-turn budget without ever finalizing.
    let replies = (0..16)
        .map(|i| AssistantTurn::tool_call(format!("c{i}"), "search_text", r#"{"needle":"x"}"#));
    let model = ScriptedModel::new(replies);

    let outcome = Agent::new(model, registry("."), executor)
        .run("loop forever")
        .await
        .expect("agent run");

    assert!(matches!(outcome, AgentOutcome::Failed { .. }));
}
