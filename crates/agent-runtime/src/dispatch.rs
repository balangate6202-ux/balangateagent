//! The seam between the model loop and the security core. Every tool call the model
//! emits is mapped to an `agent_core::ToolInvocation` and run through
//! `evaluate_invocation` before anything executes. The model can never reach an
//! executor for a denied call, and a call that needs approval surfaces an
//! `ApprovalCard` instead of running.

use std::collections::HashMap;
use std::path::PathBuf;

use agent_core::{
    ApprovalCard, ConnectorCapability, PolicyDecision, ToolInvocation, evaluate_invocation,
};
use serde_json::Value;

use crate::model::WireFunction;

/// Executes an allowed tool call. Implementations must still treat path validation
/// as advisory and re-bind validation to use at execution time (see
/// `SECURITY_EXECUTION_NOTES.md`); the policy gate is necessary, not sufficient.
///
/// `execute` is async so connectors that perform I/O (HTTP to n8n, cloud calls) share
/// one seam with synchronous executors, which return a ready future.
pub trait ToolExecutor {
    fn execute(
        &self,
        tool: &str,
        action: &str,
        parameters: &Value,
    ) -> impl std::future::Future<Output = Result<Value, String>> + Send;
}

/// Static description of one tool the model may call, including the security
/// metadata the policy gate needs.
#[derive(Debug, Clone)]
pub struct ToolSpec {
    pub function_name: String,
    pub tool: String,
    pub action: String,
    pub description: String,
    /// `None` means "capability unknown", which the policy gate treats as L3-approval.
    pub capability: Option<ConnectorCapability>,
    /// Whether this tool's path parameters resolve inside the authorized workspace.
    pub uses_workspace: bool,
    pub parameters_schema: Value,
}

impl ToolSpec {
    /// True when this tool can change state outside the process (write / external side
    /// effect), so Plan Mode must withhold it until the plan is approved. Unknown
    /// capability is treated as side-effecting (fail-closed).
    pub fn is_side_effecting(&self) -> bool {
        match self.capability {
            Some(cap) => !cap.declared_read_only || cap.has_external_side_effect,
            None => true,
        }
    }
}

/// The set of tools exposed to the model, plus the authorized workspace root.
#[derive(Debug, Clone, Default)]
pub struct ToolRegistry {
    specs: HashMap<String, ToolSpec>,
    order: Vec<String>,
    workspace: Option<PathBuf>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_workspace(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: Some(workspace.into()),
            ..Self::default()
        }
    }

    pub fn register(&mut self, spec: ToolSpec) -> &mut Self {
        if !self.specs.contains_key(&spec.function_name) {
            self.order.push(spec.function_name.clone());
        }
        self.specs.insert(spec.function_name.clone(), spec);
        self
    }

    pub fn get(&self, function_name: &str) -> Option<&ToolSpec> {
        self.specs.get(function_name)
    }

    /// 按注册顺序遍历所有工具规格(构件注册表据此汇集)。
    pub fn iter(&self) -> impl Iterator<Item = &ToolSpec> {
        self.order
            .iter()
            .filter_map(move |name| self.specs.get(name))
    }

    /// The OpenAI `tools` array advertised to the model, in registration order.
    pub fn schema(&self) -> Value {
        Value::Array(
            self.order
                .iter()
                .filter_map(|name| self.specs.get(name))
                .map(spec_schema)
                .collect(),
        )
    }

    /// The `tools` array restricted to the given function names (registration order),
    /// used when a skill grants only a subset of registered tools.
    pub fn schema_for(&self, function_names: &[String]) -> Value {
        Value::Array(
            self.order
                .iter()
                .filter(|name| function_names.iter().any(|g| g == *name))
                .filter_map(|name| self.specs.get(name))
                .map(spec_schema)
                .collect(),
        )
    }
}

fn spec_schema(spec: &ToolSpec) -> Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": spec.function_name,
            "description": spec.description,
            "parameters": spec.parameters_schema,
        }
    })
}

/// The outcome of gating and (where allowed) executing one tool call.
#[derive(Debug, Clone, PartialEq)]
pub enum Dispatch {
    Executed { result: Value },
    Denied { reason: String },
    NeedsApproval { card: ApprovalCard },
    Failed { error: String },
}

/// Map and gate a single model tool call. Returns `Failed`/`Denied` rather than
/// panicking on a malformed or unknown call so the agent can feed the reason back
/// to the model.
pub async fn dispatch_tool_call<E: ToolExecutor>(
    call: &WireFunction,
    registry: &ToolRegistry,
    executor: &E,
    model_explanation: Option<String>,
) -> Dispatch {
    let Some(spec) = registry.get(&call.name) else {
        return Dispatch::Denied {
            reason: format!("unknown tool {:?}", call.name),
        };
    };

    let parameters = if call.arguments.trim().is_empty() {
        Value::Object(serde_json::Map::new())
    } else {
        match serde_json::from_str::<Value>(&call.arguments) {
            Ok(value) => value,
            Err(error) => {
                return Dispatch::Denied {
                    reason: format!("arguments are not valid JSON: {error}"),
                };
            }
        }
    };

    let mut invocation = ToolInvocation::new(&spec.tool, &spec.action, parameters.clone());
    if spec.uses_workspace {
        if let Some(workspace) = registry.workspace.as_ref() {
            invocation = invocation.within_workspace(workspace);
        }
    }

    let decision = evaluate_invocation(&invocation, spec.capability);
    match &decision {
        PolicyDecision::Allow { .. } => {
            match executor
                .execute(&spec.tool, &spec.action, &parameters)
                .await
            {
                Ok(result) => Dispatch::Executed { result },
                Err(error) => Dispatch::Failed { error },
            }
        }
        PolicyDecision::RequireApproval { .. } => {
            match ApprovalCard::from_invocation(&invocation, &decision, model_explanation) {
                Some(card) => Dispatch::NeedsApproval { card },
                None => Dispatch::Failed {
                    error: "approval decision unexpectedly produced no card".to_owned(),
                },
            }
        }
        PolicyDecision::Deny { reason } => Dispatch::Denied {
            reason: reason.clone(),
        },
    }
}
