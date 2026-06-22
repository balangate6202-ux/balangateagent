//! Checkpoint persistence and restart anti-replay: an already-executed call is never
//! run twice, a checkpoint round-trips through JSON, and a restored session does not
//! re-execute side effects captured in its executed-call set.

use std::sync::{Arc, Mutex};

use agent_core::{ConnectorCapability, TaskState};
use agent_runtime::{
    AgentOutcome, AgentSession, Checkpoint, ScriptedModel, ToolExecutor, ToolRegistry, ToolSpec,
    model::AssistantTurn,
};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct CountingExecutor {
    calls: Arc<Mutex<u32>>,
}
impl CountingExecutor {
    fn count(&self) -> u32 {
        *self.calls.lock().unwrap()
    }
}
impl ToolExecutor for CountingExecutor {
    fn execute(
        &self,
        tool: &str,
        _action: &str,
        _params: &Value,
    ) -> impl std::future::Future<Output = Result<Value, String>> + Send {
        *self.calls.lock().unwrap() += 1;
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
async fn a_repeated_call_id_executes_only_once() {
    let executor = CountingExecutor::default();
    // The model issues the SAME call id "c1" twice; the second must be skipped.
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "search_text", r#"{"needle":"x"}"#),
        AssistantTurn::tool_call("c1", "search_text", r#"{"needle":"x"}"#),
        AssistantTurn::message("Done."),
    ]);
    let mut session = AgentSession::new(model, registry(), executor.clone());
    let outcome = session.start("go").await.unwrap();

    match outcome {
        AgentOutcome::Responded { audit, .. } => {
            assert_eq!(audit.iter().filter(|r| r.decision == "executed").count(), 1);
            assert_eq!(
                audit
                    .iter()
                    .filter(|r| r.decision == "skipped_replay")
                    .count(),
                1
            );
        }
        other => panic!("expected Responded, got {other:?}"),
    }
    assert_eq!(executor.count(), 1, "side effect must run exactly once");
}

#[tokio::test]
async fn checkpoint_round_trips_through_json() {
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "search_text", r#"{"needle":"x"}"#),
        AssistantTurn::message("Done."),
    ]);
    let mut session = AgentSession::new(model, registry(), CountingExecutor::default());
    session.start("find x").await.unwrap();

    let checkpoint = session.checkpoint();
    let restored = Checkpoint::from_json(&checkpoint.to_json().unwrap()).unwrap();
    assert_eq!(restored, checkpoint);
    assert_eq!(restored.task, "find x");
    assert_eq!(restored.state, TaskState::Verifying);
    assert_eq!(restored.executed_call_ids, vec!["c1".to_string()]);
}

#[tokio::test]
async fn a_restored_session_does_not_re_execute_completed_side_effects() {
    // Run once: executes c1, then checkpoint mid-flight with c1 still queued as pending.
    let mut checkpoint = {
        let model = ScriptedModel::new(vec![
            AssistantTurn::tool_call("c1", "search_text", r#"{"needle":"x"}"#),
            AssistantTurn::message("Done."),
        ]);
        let mut session = AgentSession::new(model, registry(), CountingExecutor::default());
        session.start("go").await.unwrap();
        session.checkpoint()
    };
    // Simulate a crash after executing c1 but before the result was durably recorded:
    // c1 is re-queued as pending while remaining in executed_call_ids.
    checkpoint.pending = vec![agent_runtime::WireToolCall {
        id: "c1".into(),
        kind: "function".into(),
        function: agent_runtime::model::WireFunction {
            name: "search_text".into(),
            arguments: r#"{"needle":"x"}"#.into(),
        },
    }];
    checkpoint.state = TaskState::Running;

    // Restore with a FRESH executor and resume; the re-queued c1 must not run again.
    let fresh = CountingExecutor::default();
    let model = ScriptedModel::new(vec![AssistantTurn::message("Resumed.")]);
    let mut session = AgentSession::restore(model, registry(), fresh.clone(), checkpoint);
    let outcome = session.resume().await.unwrap();

    assert!(matches!(outcome, AgentOutcome::Responded { .. }));
    assert_eq!(fresh.count(), 0, "restored side effect must not re-execute");
    assert!(
        outcome
            .audit()
            .iter()
            .any(|r| r.decision == "skipped_replay")
    );
}
