//! Task decomposition driven end-to-end: a plan's steps each run as a real agent
//! sub-task session via SessionStepRunner, completing on the session's own evidence.
#![cfg(feature = "autonomy-pack")]

use agent_core::ConnectorCapability;
use agent_runtime::{
    AgentSession, PlanResult, PlanStep, ScriptedModel, SessionStepRunner, TaskPlan, ToolExecutor,
    ToolRegistry, ToolSpec, model::AssistantTurn,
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

fn registry() -> ToolRegistry {
    let mut registry = ToolRegistry::with_workspace(".");
    registry.register(ToolSpec {
        function_name: "search_text".into(),
        tool: "fs".into(),
        action: "search".into(),
        description: "search".into(),
        capability: Some(ConnectorCapability::read_only()),
        uses_workspace: false,
        parameters_schema: json!({"type":"object"}),
    });
    registry
}

#[tokio::test]
async fn a_two_step_plan_runs_each_step_as_a_session_and_completes() {
    let mut plan = TaskPlan::new(
        "investigate",
        vec![
            PlanStep::new("locate", "search for the marker", 2, vec![]),
            PlanStep::new(
                "report",
                "search again and report",
                2,
                vec!["locate".into()],
            ),
        ],
    )
    .unwrap();

    // Each step runs a fresh session that calls a tool (so completion carries evidence)
    // and then finalizes.
    let mut runner = SessionStepRunner::new(|task: &str| {
        let model = ScriptedModel::new(vec![
            AssistantTurn::tool_call("c1", "search_text", r#"{"needle":"x"}"#),
            AssistantTurn::message("step done"),
        ]);
        let _ = task;
        AgentSession::new(model, registry(), OkExecutor)
    });

    assert_eq!(plan.run(&mut runner).await.unwrap(), PlanResult::Completed);
    assert!(plan.is_complete());
    // each step recorded its execution evidence
    for step in &plan.steps {
        let evidence = step.evidence.as_ref().expect("step has evidence");
        assert_eq!(evidence.executed_actions, vec!["fs.search".to_string()]);
    }
}

#[tokio::test]
async fn a_step_whose_session_executes_nothing_is_unverified_and_fails() {
    let mut plan =
        TaskPlan::new("noop", vec![PlanStep::new("s", "just answer", 1, vec![])]).unwrap();

    // The session answers immediately without any tool call -> no evidence.
    let mut runner = SessionStepRunner::new(|_task: &str| {
        let model = ScriptedModel::new(vec![AssistantTurn::message("done without doing anything")]);
        AgentSession::new(model, registry(), OkExecutor)
    });

    assert_eq!(
        plan.run(&mut runner).await.unwrap(),
        PlanResult::Failed { step: "s".into() }
    );
}
