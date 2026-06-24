//! Delegation enforced end-to-end in a live session: a session running under a grant
//! is restricted to the grant's tool set, consumes its tool-call budget, and is denied
//! when the grant is not active.
#![cfg(feature = "collaboration-pack")]

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use agent_core::ConnectorCapability;
use agent_runtime::{
    AgentOutcome, AgentSession, ApprovalOutcome, Budget, DelegationContext, DelegationKernel,
    GrantRequest, GrantStatus, ScriptedModel, ToolExecutor, ToolRegistry, ToolSpec,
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

fn registry() -> ToolRegistry {
    let mut registry = ToolRegistry::with_workspace(".");
    for name in ["read_file", "search_text"] {
        registry.register(ToolSpec {
            function_name: name.into(),
            tool: "fs".into(),
            action: "search".into(),
            description: name.into(),
            capability: Some(ConnectorCapability::read_only()),
            uses_workspace: false,
            parameters_schema: json!({"type":"object"}),
        });
    }
    registry
}

/// A grant for "child" that allows only read_file, with a 2 tool-call budget.
fn read_only_context() -> DelegationContext {
    let mut kernel = DelegationKernel::new();
    let root = kernel.register_root(
        "root",
        "t",
        vec!["/ws".into()],
        agent_core::Classification::Internal,
        vec!["read_file".into(), "search_text".into()],
        100,
        Budget {
            tokens: 1000,
            tool_calls: 50,
        },
    );
    let child = kernel
        .issue(
            root,
            GrantRequest {
                child_agent: "child".into(),
                parent_task: "t".into(),
                workspace_roots: vec!["/ws".into()],
                max_classification: agent_core::Classification::Internal,
                tool_grants: vec!["read_file".into()], // narrower: only read_file
                expires_at: 80,
                budget: Budget {
                    tokens: 100,
                    tool_calls: 2,
                },
            },
            agent_runtime::ApprovalOutcome::NotEvaluated,
        )
        .unwrap();
    DelegationContext::from_grant(kernel.get(child).unwrap())
}

#[tokio::test]
async fn a_non_granted_tool_is_denied_under_delegation() {
    // The grant allows only read_file; the model calls search_text.
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "search_text", r#"{}"#),
        AssistantTurn::message("Cannot use that tool."),
    ]);
    let mut session =
        AgentSession::new(model, registry(), OkExecutor).under_delegation(read_only_context());
    match session.start("go").await.unwrap() {
        AgentOutcome::Responded { audit, .. } => {
            assert_eq!(audit[0].decision, "denied");
            assert!(audit[0].detail.contains("not granted by the delegation"));
        }
        other => panic!("expected Responded, got {other:?}"),
    }
}

#[tokio::test]
async fn the_grant_budget_caps_executed_calls() {
    // Budget is 2 tool-calls; the model calls read_file three times.
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "read_file", r#"{}"#),
        AssistantTurn::tool_call("c2", "read_file", r#"{}"#),
        AssistantTurn::tool_call("c3", "read_file", r#"{}"#),
        AssistantTurn::message("Budget reached."),
    ]);
    let mut session =
        AgentSession::new(model, registry(), OkExecutor).under_delegation(read_only_context());
    match session.start("go").await.unwrap() {
        AgentOutcome::Responded { audit, .. } => {
            assert_eq!(audit.iter().filter(|r| r.decision == "executed").count(), 2);
            let denied = audit.iter().find(|r| r.decision == "denied").unwrap();
            assert!(denied.detail.contains("budget is exhausted"));
        }
        other => panic!("expected Responded, got {other:?}"),
    }
}

#[tokio::test]
async fn a_suspended_grant_denies_all_calls() {
    let mut context = read_only_context();
    context.set_status(GrantStatus::Suspended);
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "read_file", r#"{}"#),
        AssistantTurn::message("Grant suspended."),
    ]);
    let mut session = AgentSession::new(model, registry(), OkExecutor).under_delegation(context);
    match session.start("go").await.unwrap() {
        AgentOutcome::Responded { audit, .. } => {
            assert_eq!(audit[0].decision, "denied");
            assert!(audit[0].detail.contains("not active"));
        }
        other => panic!("expected Responded, got {other:?}"),
    }
}

/// An executor that, on its first call, performs a control-plane `suspend` on the shared
/// kernel — simulating a parent suspend cascade landing while the session is mid-flight.
#[derive(Clone)]
struct SuspendOnFirstCall {
    kernel: Arc<Mutex<DelegationKernel>>,
    grant: u64,
    fired: Arc<AtomicBool>,
}
impl ToolExecutor for SuspendOnFirstCall {
    fn execute(
        &self,
        tool: &str,
        _action: &str,
        _params: &Value,
    ) -> impl std::future::Future<Output = Result<Value, String>> + Send {
        if !self.fired.swap(true, Ordering::SeqCst) {
            self.kernel.lock().unwrap().suspend(self.grant);
        }
        std::future::ready(Ok(json!({ "ran": tool })))
    }
}

#[tokio::test]
async fn a_kernel_suspend_mid_session_denies_the_next_delegated_call() {
    // A live context wired to the kernel's status cell. The session runs two calls; the
    // first triggers a kernel suspend, which the second must observe live and be denied.
    let kernel = Arc::new(Mutex::new(DelegationKernel::new()));
    let (child, context) = {
        let mut k = kernel.lock().unwrap();
        let root = k.register_root(
            "root",
            "t",
            vec!["/ws".into()],
            agent_core::Classification::Internal,
            vec!["read_file".into(), "search_text".into()],
            100,
            Budget {
                tokens: 1000,
                tool_calls: 50,
            },
        );
        let child = k
            .issue(
                root,
                GrantRequest {
                    child_agent: "child".into(),
                    parent_task: "t".into(),
                    workspace_roots: vec!["/ws".into()],
                    max_classification: agent_core::Classification::Internal,
                    tool_grants: vec!["read_file".into()],
                    expires_at: 80,
                    budget: Budget {
                        tokens: 100,
                        tool_calls: 5,
                    },
                },
                ApprovalOutcome::NotEvaluated,
            )
            .unwrap();
        let context = k.context_for(child).unwrap();
        (child, context)
    };

    let executor = SuspendOnFirstCall {
        kernel: kernel.clone(),
        grant: child,
        fired: Arc::new(AtomicBool::new(false)),
    };
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "read_file", r#"{}"#),
        AssistantTurn::tool_call("c2", "read_file", r#"{}"#),
        AssistantTurn::message("done"),
    ]);
    let mut session = AgentSession::new(model, registry(), executor).under_delegation(context);
    match session.start("go").await.unwrap() {
        AgentOutcome::Responded { audit, .. } => {
            // First call executed; the live suspend then denies the second.
            assert_eq!(audit.iter().filter(|r| r.decision == "executed").count(), 1);
            let denied = audit
                .iter()
                .find(|r| r.decision == "denied")
                .expect("second call denied");
            assert!(denied.detail.contains("not active"));
        }
        other => panic!("expected Responded, got {other:?}"),
    }
}
