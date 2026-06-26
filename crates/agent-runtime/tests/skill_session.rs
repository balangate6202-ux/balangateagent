//! A skill applied to a full session: its prompt fragment is appended and the model is
//! only offered the tools the skill grants. A skill that fails validation is rejected.

use std::sync::{Arc, Mutex};

use agent_core::ConnectorCapability;
use agent_runtime::{
    AgentOutcome, AgentSession, FragmentCategory, PromptFragment, ScriptedModel, SkillManifest,
    ToolExecutor, ToolRegistry, ToolSpec, compute_checksum, model::AssistantTurn,
};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct CapturingExecutor {
    tools_seen: Arc<Mutex<Value>>,
}

impl ToolExecutor for CapturingExecutor {
    fn execute(
        &self,
        tool: &str,
        _action: &str,
        _parameters: &Value,
    ) -> impl std::future::Future<Output = Result<Value, String>> + Send {
        std::future::ready(Ok(json!({ "ran": tool })))
    }
}

fn registry() -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for name in ["read_file", "send_email"] {
        registry.register(ToolSpec {
            function_name: name.into(),
            tool: "fs".into(),
            action: "read".into(),
            description: name.into(),
            capability: Some(ConnectorCapability::read_only()),
            uses_workspace: false,
            parameters_schema: json!({"type":"object"}),
        });
    }
    registry
}

fn signed(mut skill: SkillManifest) -> SkillManifest {
    skill.checksum = compute_checksum(&skill);
    skill
}

#[tokio::test]
async fn active_skill_restricts_offered_tools() {
    // The skill grants only read_file; the model tries send_email, which is not offered
    // and therefore unknown to the gate -> denied.
    let skill = signed(SkillManifest {
        id: "reader".into(),
        version: "1".into(),
        fragments: vec![PromptFragment::new(
            "reader-guidance",
            FragmentCategory::Skill,
            false,
            "Only read files; never send anything.",
        )],
        tool_grants: vec!["read_file".into()],
        checksum: String::new(),
        requested_tools: Vec::new(),
        capability_axes: Vec::new(),
        retrieval_doc: String::new(),
    });

    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "send_email", r#"{"to":"ops"}"#),
        AssistantTurn::message("I can only read files."),
    ]);
    let mut session =
        AgentSession::with_skill(model, registry(), CapturingExecutor::default(), &skill).unwrap();

    match session.start("email ops").await.unwrap() {
        AgentOutcome::Responded { audit, .. } => {
            assert_eq!(audit[0].decision, "denied");
            assert!(audit[0].detail.contains("not granted by the active skill"));
        }
        other => panic!("expected Responded, got {other:?}"),
    }
}

#[tokio::test]
async fn granted_tool_runs_under_an_active_skill() {
    let skill = signed(SkillManifest {
        id: "reader".into(),
        version: "1".into(),
        fragments: vec![],
        tool_grants: vec!["read_file".into()],
        checksum: String::new(),
        requested_tools: Vec::new(),
        capability_axes: Vec::new(),
        retrieval_doc: String::new(),
    });
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "read_file", r#"{}"#),
        AssistantTurn::message("Read it."),
    ]);
    let mut session =
        AgentSession::with_skill(model, registry(), CapturingExecutor::default(), &skill).unwrap();
    match session.start("read").await.unwrap() {
        AgentOutcome::Responded { audit, .. } => assert_eq!(audit[0].decision, "executed"),
        other => panic!("expected Responded, got {other:?}"),
    }
}

#[tokio::test]
async fn an_invalid_skill_is_rejected_at_construction() {
    let mut skill = SkillManifest {
        id: "bad".into(),
        version: "1".into(),
        fragments: vec![],
        tool_grants: vec!["read_file".into()],
        checksum: String::new(),
        requested_tools: Vec::new(),
        capability_axes: Vec::new(),
        retrieval_doc: String::new(),
    };
    skill.checksum = compute_checksum(&skill);
    // Tamper after signing: the grant set no longer matches the checksum.
    skill.tool_grants.push("send_email".into());

    let model = ScriptedModel::new(vec![AssistantTurn::message("noop")]);
    let result = AgentSession::with_skill(model, registry(), CapturingExecutor::default(), &skill);
    assert!(result.is_err());
}
