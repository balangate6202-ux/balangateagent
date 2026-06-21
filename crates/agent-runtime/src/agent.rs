//! The agent loop. It drives the model with native tool calling, routes every tool
//! call through the policy gate (`dispatch`), and advances the `agent_core` task
//! state machine. Allowed calls execute and their results feed back to the model;
//! denied or failed calls feed their reason back so the model can adapt; a call that
//! needs approval suspends the task and returns an `ApprovalCard`.

use agent_core::{ApprovalCard, TaskEvent, TaskState, transition};
use anyhow::Result;
use serde::Serialize;
use serde_json::json;

use crate::dispatch::{Dispatch, ToolExecutor, ToolRegistry, dispatch_tool_call};
use crate::model::{ChatMessage, Model};

const MAX_TURNS: u32 = 12;

const SYSTEM_PROMPT: &str = "You are a coding agent working inside an authorized workspace. \
Use the provided tools to inspect the project and apply edits; do not answer from memory. \
Locate code with the listing or search tools, read the file, then edit it. Call one tool at \
a time. When the task is complete, reply with a short plain-text confirmation and no tool call. \
If a tool call is denied, do not retry the same call; adjust your approach or explain why you \
cannot proceed.";

/// One entry in the task audit trail: what the model tried and what the gate decided.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DispatchRecord {
    pub tool: String,
    pub action: String,
    pub decision: String,
    pub detail: String,
}

/// The terminal (for this turn batch) result of running the agent. `Responded` means
/// the model finished with a text answer and the task advanced to `Verifying`; the
/// verification phase itself is a documented post-V1 step, not yet wired.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentOutcome {
    Responded {
        response: String,
        state: TaskState,
        audit: Vec<DispatchRecord>,
    },
    AwaitingApproval {
        card: ApprovalCard,
        state: TaskState,
        audit: Vec<DispatchRecord>,
    },
    Failed {
        reason: String,
        state: TaskState,
        audit: Vec<DispatchRecord>,
    },
}

pub struct Agent<M, E> {
    model: M,
    registry: ToolRegistry,
    executor: E,
}

impl<M: Model, E: ToolExecutor> Agent<M, E> {
    pub fn new(model: M, registry: ToolRegistry, executor: E) -> Self {
        Self {
            model,
            registry,
            executor,
        }
    }

    pub async fn run(mut self, task: &str) -> Result<AgentOutcome> {
        let tools = self.registry.schema();
        let mut transcript = vec![
            ChatMessage::new("system", SYSTEM_PROMPT),
            ChatMessage::new("user", task),
        ];
        let mut audit = Vec::new();

        // Planning -> Running is the explicit start of execution.
        let mut state =
            transition(TaskState::Planning, TaskEvent::Start).map_err(anyhow::Error::msg)?;

        let mut turns = 0;
        while turns < MAX_TURNS {
            turns += 1;
            let turn = self.model.complete(&transcript, &tools).await?;

            if turn.tool_calls.is_empty() {
                let response = turn.content.unwrap_or_default();
                state = transition(state, TaskEvent::Verify).map_err(anyhow::Error::msg)?;
                return Ok(AgentOutcome::Responded {
                    response,
                    state,
                    audit,
                });
            }

            transcript.push(ChatMessage::assistant_tool_calls(turn.tool_calls.clone()));
            let explanation = turn.content.clone();

            for call in &turn.tool_calls {
                let dispatch = dispatch_tool_call(
                    &call.function,
                    &self.registry,
                    &self.executor,
                    explanation.clone(),
                );
                let spec = self.registry.get(&call.function.name);
                let (tool, action) = spec
                    .map(|s| (s.tool.clone(), s.action.clone()))
                    .unwrap_or_else(|| (call.function.name.clone(), String::new()));

                match dispatch {
                    Dispatch::Executed { result } => {
                        audit.push(DispatchRecord {
                            tool,
                            action,
                            decision: "executed".into(),
                            detail: String::new(),
                        });
                        transcript.push(ChatMessage::tool_result(
                            &call.id,
                            json!({ "ok": true, "result": result }).to_string(),
                        ));
                    }
                    Dispatch::Denied { reason } => {
                        audit.push(DispatchRecord {
                            tool,
                            action,
                            decision: "denied".into(),
                            detail: reason.clone(),
                        });
                        transcript.push(ChatMessage::tool_result(
                            &call.id,
                            json!({ "ok": false, "denied": reason }).to_string(),
                        ));
                    }
                    Dispatch::Failed { error } => {
                        audit.push(DispatchRecord {
                            tool,
                            action,
                            decision: "failed".into(),
                            detail: error.clone(),
                        });
                        transcript.push(ChatMessage::tool_result(
                            &call.id,
                            json!({ "ok": false, "error": error }).to_string(),
                        ));
                    }
                    Dispatch::NeedsApproval { card } => {
                        audit.push(DispatchRecord {
                            tool,
                            action,
                            decision: "needs_approval".into(),
                            detail: card.reasons.join("; "),
                        });
                        state = transition(state, TaskEvent::RequestApproval)
                            .map_err(anyhow::Error::msg)?;
                        return Ok(AgentOutcome::AwaitingApproval { card, state, audit });
                    }
                }
            }
        }

        Ok(AgentOutcome::Failed {
            reason: format!("agent exceeded {MAX_TURNS} turns"),
            state,
            audit,
        })
    }
}
