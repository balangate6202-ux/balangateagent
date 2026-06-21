use std::sync::{Arc, Mutex};

use agent_core::{ConnectorCapability, RiskLevel, TaskState};
use agent_runtime::{
    AgentOutcome, AgentSession, ScriptedModel, ToolExecutor, ToolRegistry, ToolSpec,
    WorkspaceExecutor, model::AssistantTurn,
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
    fn execute(
        &self,
        tool: &str,
        _action: &str,
        _parameters: &Value,
    ) -> impl std::future::Future<Output = Result<Value, String>> + Send {
        self.calls.lock().unwrap().push(tool.to_string());
        std::future::ready(Ok(json!({ "ran": tool })))
    }
}

fn search_spec() -> ToolSpec {
    ToolSpec {
        function_name: "search_text".into(),
        tool: "fs".into(),
        action: "search".into(),
        description: "Search files for a substring.".into(),
        capability: Some(ConnectorCapability::read_only()),
        uses_workspace: false,
        parameters_schema: json!({"type":"object","properties":{"needle":{"type":"string"}}}),
    }
}

fn read_spec() -> ToolSpec {
    ToolSpec {
        function_name: "read_file".into(),
        tool: "fs".into(),
        action: "read".into(),
        description: "Read a workspace file.".into(),
        capability: Some(ConnectorCapability::read_only()),
        uses_workspace: true,
        parameters_schema: json!({"type":"object","properties":{"path":{"type":"string"}}}),
    }
}

fn send_email_spec() -> ToolSpec {
    ToolSpec {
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
    }
}

fn patch_spec() -> ToolSpec {
    ToolSpec {
        function_name: "apply_patch".into(),
        tool: "fs".into(),
        action: "patch".into(),
        description: "Replace an exact unique substring in a workspace file.".into(),
        // Local write: not read-only, no external side effect -> requires approval.
        capability: Some(ConnectorCapability {
            declared_read_only: false,
            has_external_side_effect: false,
        }),
        uses_workspace: true,
        parameters_schema: json!({"type":"object","properties":{
            "path":{"type":"string"},"expected":{"type":"string"},"replacement":{"type":"string"}
        }}),
    }
}

fn registry(workspace: impl Into<std::path::PathBuf>) -> ToolRegistry {
    let mut registry = ToolRegistry::with_workspace(workspace);
    registry
        .register(search_spec())
        .register(read_spec())
        .register(send_email_spec());
    registry
}

#[tokio::test]
async fn allowed_tool_call_executes_and_completes() {
    let executor = RecordingExecutor::default();
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "search_text", r#"{"needle":"todo"}"#),
        AssistantTurn::message("Found the TODO and reported it."),
    ]);

    let mut session = AgentSession::new(model, registry("."), executor.clone());
    let outcome = session.start("find the todo").await.expect("agent run");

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

    let mut session = AgentSession::new(model, registry("."), executor.clone());
    let outcome = session
        .start("read the password file")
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
async fn external_side_effect_suspends_for_approval_and_never_executes_until_approved() {
    let executor = RecordingExecutor::default();
    let model = ScriptedModel::new(vec![AssistantTurn::tool_call(
        "c1",
        "send_email",
        r#"{"to":"ops@example.test"}"#,
    )]);

    let mut session = AgentSession::new(model, registry("."), executor.clone());
    let outcome = session.start("email ops").await.expect("agent run");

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
        "approval-gated call must not execute before approval"
    );
}

#[tokio::test]
async fn approving_executes_the_pending_call_and_resumes() {
    let executor = RecordingExecutor::default();
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "send_email", r#"{"to":"ops@example.test"}"#),
        AssistantTurn::message("Email sent."),
    ]);

    let mut session = AgentSession::new(model, registry("."), executor.clone());
    assert!(matches!(
        session.start("email ops").await.unwrap(),
        AgentOutcome::AwaitingApproval { .. }
    ));

    let resumed = session.approve().await.expect("approve");
    match resumed {
        AgentOutcome::Responded { state, audit, .. } => {
            assert_eq!(state, TaskState::Verifying);
            assert!(
                audit
                    .iter()
                    .any(|r| r.decision == "executed_after_approval")
            );
        }
        other => panic!("expected Responded after approval, got {other:?}"),
    }
    assert_eq!(executor.executed(), vec!["n8n".to_string()]);
}

#[tokio::test]
async fn denying_feeds_the_rejection_back_and_never_executes() {
    let executor = RecordingExecutor::default();
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "send_email", r#"{"to":"ops@example.test"}"#),
        AssistantTurn::message("Understood, I will not send the email."),
    ]);

    let mut session = AgentSession::new(model, registry("."), executor.clone());
    assert!(matches!(
        session.start("email ops").await.unwrap(),
        AgentOutcome::AwaitingApproval { .. }
    ));

    let resumed = session.deny("not authorized").await.expect("deny");
    match resumed {
        AgentOutcome::Responded { audit, .. } => {
            assert!(audit.iter().any(|r| r.decision == "denied_by_approver"));
        }
        other => panic!("expected Responded after denial, got {other:?}"),
    }
    assert!(
        executor.executed().is_empty(),
        "denied call must never execute"
    );
}

#[tokio::test]
async fn approved_patch_actually_edits_the_file() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("lib.rs"), "pub fn sum() {}\n").unwrap();

    let mut reg = ToolRegistry::with_workspace(workspace.path());
    reg.register(patch_spec());
    let executor = WorkspaceExecutor::new(workspace.path()).unwrap();
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call(
            "c1",
            "apply_patch",
            r#"{"path":"lib.rs","expected":"fn sum()","replacement":"fn total()"}"#,
        ),
        AssistantTurn::message("Renamed sum to total."),
    ]);

    let mut session = AgentSession::new(model, reg, executor);
    let first = session.start("rename sum to total").await.unwrap();
    match &first {
        AgentOutcome::AwaitingApproval { card, .. } => {
            assert_eq!(card.tool, "fs");
            assert_eq!(card.action, "patch");
        }
        other => panic!("expected AwaitingApproval, got {other:?}"),
    }
    // File is untouched while approval is pending.
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("lib.rs")).unwrap(),
        "pub fn sum() {}\n"
    );

    let resumed = session.approve().await.unwrap();
    assert!(matches!(resumed, AgentOutcome::Responded { .. }));
    // The edit lands only after approval.
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("lib.rs")).unwrap(),
        "pub fn total() {}\n"
    );
}

#[tokio::test]
async fn approve_without_a_pending_call_is_an_error() {
    let model = ScriptedModel::new(vec![AssistantTurn::message("nothing to do")]);
    let mut session = AgentSession::new(model, registry("."), RecordingExecutor::default());
    session.start("noop").await.unwrap();
    assert!(session.approve().await.is_err());
}

#[tokio::test]
async fn unknown_tool_is_denied() {
    let executor = RecordingExecutor::default();
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "frobnicate", r#"{}"#),
        AssistantTurn::message("That tool is not available."),
    ]);

    let mut session = AgentSession::new(model, registry("."), executor.clone());
    let outcome = session.start("frobnicate").await.expect("agent run");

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
    // Each model turn yields one allowed call; 16 of them exceeds the 12-turn budget.
    let replies = (0..16)
        .map(|i| AssistantTurn::tool_call(format!("c{i}"), "search_text", r#"{"needle":"x"}"#));
    let model = ScriptedModel::new(replies);

    let mut session = AgentSession::new(model, registry("."), executor);
    let outcome = session.start("loop forever").await.expect("agent run");
    assert!(matches!(outcome, AgentOutcome::Failed { .. }));
}
