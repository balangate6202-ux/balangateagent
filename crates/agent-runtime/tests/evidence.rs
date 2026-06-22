//! Completion is backed by objective evidence derived from the audit, not the model's
//! word: a read-only task lists what executed but is not "effectful"; an approved
//! state-changing action makes the completion effectful.

use agent_core::ConnectorCapability;
use agent_runtime::{
    AgentOutcome, AgentSession, ScriptedModel, ToolExecutor, ToolRegistry, ToolSpec,
    model::AssistantTurn,
};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct OkExecutor;
impl ToolExecutor for OkExecutor {
    fn execute(
        &self,
        tool: &str,
        _action: &str,
        _params: &Value,
    ) -> impl std::future::Future<Output = Result<Value, String>> + Send {
        std::future::ready(Ok(json!({ "ran": tool })))
    }
}

fn spec(name: &str, action: &str, cap: ConnectorCapability) -> ToolSpec {
    ToolSpec {
        function_name: name.into(),
        tool: "fs".into(),
        action: action.into(),
        description: name.into(),
        capability: Some(cap),
        uses_workspace: false,
        parameters_schema: json!({"type":"object"}),
    }
}

#[tokio::test]
async fn read_only_completion_is_not_effectful() {
    let mut registry = ToolRegistry::with_workspace(".");
    registry.register(spec(
        "search_text",
        "search",
        ConnectorCapability::read_only(),
    ));
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "search_text", r#"{"needle":"x"}"#),
        AssistantTurn::message("Found it."),
    ]);

    let outcome = AgentSession::new(model, registry, OkExecutor)
        .start("find x")
        .await
        .unwrap();
    let evidence = outcome.completion_evidence();
    assert_eq!(evidence.executed_actions, vec!["fs.search".to_string()]);
    assert!(!evidence.effectful);
}

#[tokio::test]
async fn approved_state_change_makes_completion_effectful() {
    let mut registry = ToolRegistry::with_workspace(".");
    // Local write (not read-only, no external side effect) -> requires approval.
    registry.register(spec(
        "apply_change",
        "patch",
        ConnectorCapability {
            declared_read_only: false,
            has_external_side_effect: false,
        },
    ));
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "apply_change", r#"{}"#),
        AssistantTurn::message("Changed."),
    ]);

    let mut session = AgentSession::new(model, registry, OkExecutor);
    assert!(matches!(
        session.start("change it").await.unwrap(),
        AgentOutcome::AwaitingApproval { .. }
    ));
    let outcome = session.approve().await.unwrap();
    let evidence = outcome.completion_evidence();
    assert!(evidence.executed_actions.contains(&"fs.patch".to_string()));
    assert!(evidence.effectful);
}
