use std::sync::{Arc, Mutex};

use agent_core::{ConnectorCapability, TaskState};
use agent_runtime::{
    AgentOutcome, AgentSession, ScriptedModel, ToolExecutor, ToolRegistry, ToolSpec,
    model::AssistantTurn, register_plan_control_tools,
};
use serde_json::{Value, json};

/// Records which tools it was asked to execute, so a test can prove a side-effecting
/// call is withheld in plan mode while a read-only call still runs.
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

fn plan_registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(search_spec()).register(send_email_spec());
    register_plan_control_tools(&mut registry);
    registry
}

#[tokio::test]
async fn planning_proposes_a_plan_then_approval_resumes_to_a_response() {
    let executor = RecordingExecutor::default();
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call(
            "c1",
            "todo_write",
            r#"{"todos":[{"content":"查 K 线","status":"in_progress"},{"content":"算指标","status":"pending"}]}"#,
        ),
        AssistantTurn::tool_call(
            "c2",
            "exit_plan_mode",
            r#"{"plan":"步骤一查K线，步骤二算指标"}"#,
        ),
        AssistantTurn::message("已按计划完成。"),
    ]);

    let mut session = AgentSession::new(model, plan_registry(), executor.clone());
    session.set_planning_mode(true);

    let proposed = session.start("做个多步任务").await.expect("agent run");
    match proposed {
        AgentOutcome::PlanProposed {
            plan, todos, audit, ..
        } => {
            assert!(!plan.is_empty(), "plan text must be carried");
            assert_eq!(todos.len(), 2, "todos populated from todo_write");
            assert_eq!(todos[0].content, "查 K 线");
            assert!(
                audit
                    .iter()
                    .any(|r| r.tool == "plan" && r.action == "todo_write"),
                "todo_write recorded in audit"
            );
            assert!(
                audit
                    .iter()
                    .any(|r| r.action == "exit_plan_mode" && r.decision == "executed"),
                "exit_plan_mode recorded as executed"
            );
        }
        other => panic!("expected PlanProposed, got {other:?}"),
    }
    // The session also exposes the todos via the accessor.
    assert_eq!(session.todos().len(), 2);

    let resumed = session.approve_plan().await.expect("approve plan");
    match resumed {
        AgentOutcome::Responded { state, .. } => {
            assert_eq!(state, TaskState::Verifying);
        }
        other => panic!("expected Responded after approval, got {other:?}"),
    }
}

#[tokio::test]
async fn planning_mode_denies_side_effecting_tool_but_runs_read_only() {
    let executor = RecordingExecutor::default();
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "search_text", r#"{"needle":"todo"}"#),
        AssistantTurn::tool_call("c2", "send_email", r#"{"to":"ops@example.test"}"#),
        AssistantTurn::message("计划阶段不发邮件。"),
    ]);

    let mut session = AgentSession::new(model, plan_registry(), executor.clone());
    session.set_planning_mode(true);

    let outcome = session.start("研究并发邮件").await.expect("agent run");
    match outcome {
        AgentOutcome::Responded { audit, .. } => {
            // Read-only search executed.
            assert!(
                audit
                    .iter()
                    .any(|r| r.tool == "fs" && r.decision == "executed"),
                "read-only tool runs in plan mode"
            );
            // Side-effecting email denied by the plan-mode gate.
            let email = audit
                .iter()
                .find(|r| r.tool == "n8n")
                .expect("email call recorded");
            assert_eq!(email.decision, "denied");
        }
        other => panic!("expected Responded, got {other:?}"),
    }
    // The denied side-effecting call never reached the executor.
    assert_eq!(executor.executed(), vec!["fs".to_string()]);
}

#[tokio::test]
async fn reject_plan_without_a_proposal_is_an_error() {
    let model = ScriptedModel::new(vec![AssistantTurn::message("nothing")]);
    let mut session = AgentSession::new(model, plan_registry(), RecordingExecutor::default());
    session.start("noop").await.unwrap();
    assert!(session.reject_plan("nope").await.is_err());
    assert!(session.approve_plan().await.is_err());
}
