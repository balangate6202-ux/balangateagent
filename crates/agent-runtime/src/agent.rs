//! The agent session. It drives the model with native tool calling, routes every
//! tool call through the policy gate (`dispatch`), and advances the `agent_core` task
//! state machine. Allowed calls execute and their results feed back to the model;
//! denied or failed calls feed their reason back so the model can adapt; a call that
//! needs approval suspends the session and returns an `ApprovalCard`.
//!
//! Unlike a one-shot run, an `AgentSession` is resumable: when it returns
//! `AwaitingApproval`, the caller inspects the card and calls `approve` (which
//! authorizes and executes the pending action) or `deny` (which feeds the rejection
//! back to the model), and the session continues from where it paused.

use std::collections::VecDeque;

use agent_core::{ApprovalCard, TaskEvent, TaskState, transition};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::checkpoint::Checkpoint;
use crate::dispatch::{Dispatch, ToolExecutor, ToolRegistry, ToolSpec, dispatch_tool_call};
use crate::model::{ChatMessage, Model, TokenSink, WireToolCall};
use crate::todo::parse_todo_write_args;

const MAX_TURNS: u32 = 12;
/// How many times to nudge a "thinking-only" (empty) turn to finalize before giving up.
const MAX_EMPTY_REPLIES: u32 = 2;

/// One entry in the task audit trail: what the model tried and what the gate decided.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchRecord {
    /// The originating tool-call id — uniquely identifies this invocation, so a canvas
    /// can key one node per call. `serde(default)` keeps older checkpoints (which lacked
    /// the field) deserializable.
    #[serde(default)]
    pub call_id: String,
    pub tool: String,
    pub action: String,
    pub decision: String,
    pub detail: String,
}

/// The result of running the session up to its next pause or terminal state.
/// `Responded` means the model finished with a text answer and the task advanced to
/// `Verifying` (the verification phase itself is a documented post-V1 step).
/// `AwaitingApproval` means a tool call needs a human decision; call `approve`/`deny`.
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
    /// The model submitted a plan via `exit_plan_mode` and is waiting for a human to
    /// `approve_plan`/`reject_plan`. Carries the proposed plan text and the current todos.
    PlanProposed {
        plan: String,
        todos: Vec<crate::todo::TodoItem>,
        state: TaskState,
        audit: Vec<DispatchRecord>,
    },
}

/// Objective evidence for a completion, derived from the audit — not the model's word.
/// `executed_actions` are the tool calls that actually ran; `effectful` is true when an
/// approval-gated (state-changing) action was authorized and executed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CompletionEvidence {
    pub executed_actions: Vec<String>,
    pub effectful: bool,
}

impl AgentOutcome {
    /// The audit trail accumulated so far, regardless of which outcome this is.
    pub fn audit(&self) -> &[DispatchRecord] {
        match self {
            AgentOutcome::Responded { audit, .. }
            | AgentOutcome::AwaitingApproval { audit, .. }
            | AgentOutcome::Failed { audit, .. }
            | AgentOutcome::PlanProposed { audit, .. } => audit,
        }
    }

    /// Summarize what objectively executed, so a completion is backed by the kernel's
    /// own records rather than the model's claim. Read-only tasks legitimately have no
    /// effectful action; a state change appears as an `executed_after_approval` entry.
    pub fn completion_evidence(&self) -> CompletionEvidence {
        let mut executed_actions = Vec::new();
        let mut effectful = false;
        for record in self.audit() {
            match record.decision.as_str() {
                "executed" => executed_actions.push(format!("{}.{}", record.tool, record.action)),
                "executed_after_approval" => {
                    executed_actions.push(format!("{}.{}", record.tool, record.action));
                    effectful = true;
                }
                _ => {}
            }
        }
        CompletionEvidence {
            executed_actions,
            effectful,
        }
    }
}

/// A resumable agent run. Holds the model, the tool registry, the executor, and the
/// live conversation/lifecycle state between pauses.
pub struct AgentSession<M, E> {
    model: M,
    registry: ToolRegistry,
    executor: E,
    tools: Value,
    system_prompt: String,
    /// When a skill is active, only these tool function names may be called; others are
    /// denied at dispatch even though they remain in the registry.
    allowed_tools: Option<Vec<String>>,
    task: String,
    transcript: Vec<ChatMessage>,
    audit: Vec<DispatchRecord>,
    state: TaskState,
    turns: u32,
    /// Consecutive thinking-only (empty) turns nudged to finalize; bounds the auto-continue.
    empty_replies: u32,
    /// Unprocessed tool calls from the current assistant turn. When the session is
    /// `AwaitingApproval`, the front of this queue is the call awaiting a decision.
    pending: VecDeque<WireToolCall>,
    /// Ids of tool calls that have already executed, so a restored or replayed call is
    /// not run a second time (restart anti-replay).
    executed_call_ids: Vec<String>,
    /// Where streamed assistant tokens go. Defaults to a no-op sink; the IPC server
    /// attaches a live one so it can forward `ServerEvent::Token` to a client.
    token_sink: TokenSink,
    /// Whether to drive turns with server-side token streaming. Default `true`. Set
    /// `false` for endpoints whose streaming is unreliable (e.g. some local LM Studio
    /// builds return an empty/hanging stream); the turn then uses one-shot `complete`.
    streaming: bool,
    /// When the session runs under a delegation, calls are additionally constrained to
    /// the grant's tool set, budget, and status.
    #[cfg(feature = "collaboration-pack")]
    delegation: Option<crate::delegation::DelegationContext>,
    /// Plan Mode: while true, side-effecting tools are withheld (denied) so the model
    /// can only read and plan until its plan is approved.
    planning_only: bool,
    /// The current todo list, rewritten wholesale by the `todo_write` control tool.
    todos: Vec<crate::todo::TodoItem>,
    /// The plan submitted via `exit_plan_mode`, pending human approval.
    proposed_plan: Option<String>,
    /// True between `exit_plan_mode` and `approve_plan`/`reject_plan`.
    awaiting_plan_approval: bool,
}

impl<M: Model, E: ToolExecutor> AgentSession<M, E> {
    pub fn new(model: M, registry: ToolRegistry, executor: E) -> Self {
        let tools = registry.schema();
        let system_prompt = crate::prompt::PromptAssembler::defaults().assemble();
        Self::build(model, registry, executor, tools, system_prompt, None)
    }

    /// Construct a session with a skill active: its prompt fragments are appended and
    /// the advertised tools are restricted to the skill's grants. Fails if the skill
    /// does not validate (bad checksum, unknown grant, core-fragment conflict, secret).
    pub fn with_skill(
        model: M,
        registry: ToolRegistry,
        executor: E,
        skill: &crate::skill::SkillManifest,
    ) -> Result<Self> {
        let base = crate::prompt::PromptAssembler::defaults();
        let (system_prompt, tools) =
            crate::skill::activate(skill, &registry, &base).map_err(anyhow::Error::msg)?;
        Ok(Self::build(
            model,
            registry,
            executor,
            tools,
            system_prompt,
            Some(skill.tool_grants.clone()),
        ))
    }

    fn build(
        model: M,
        registry: ToolRegistry,
        executor: E,
        tools: Value,
        system_prompt: String,
        allowed_tools: Option<Vec<String>>,
    ) -> Self {
        Self {
            model,
            registry,
            executor,
            tools,
            system_prompt,
            allowed_tools,
            task: String::new(),
            transcript: Vec::new(),
            audit: Vec::new(),
            state: TaskState::Planning,
            turns: 0,
            empty_replies: 0,
            pending: VecDeque::new(),
            executed_call_ids: Vec::new(),
            token_sink: TokenSink::none(),
            streaming: true,
            #[cfg(feature = "collaboration-pack")]
            delegation: None,
            planning_only: false,
            todos: Vec::new(),
            proposed_plan: None,
            awaiting_plan_approval: false,
        }
    }

    /// Choose whether turns stream server-side (`true`, default) or use one-shot
    /// `complete` (`false`, for endpoints with unreliable streaming).
    pub fn set_streaming(&mut self, streaming: bool) {
        self.streaming = streaming;
    }

    /// Kernel-side exposure gate (SP1): restrict the advertised + dispatchable tools to
    /// `allowed`. Recomputes the advertised tool schema via `schema_for`; tools outside the
    /// set are denied at dispatch even though they remain registered (same mechanism as a
    /// skill's grants). Pass an already capability-filtered set (e.g. from `effective_tools`);
    /// include the plan-control tools if Plan Mode may be used.
    pub fn set_allowed_tools(&mut self, allowed: Vec<String>) {
        self.tools = self.registry.schema_for(&allowed);
        self.allowed_tools = Some(allowed);
    }

    /// Attach a sink for streamed assistant tokens (the IPC server forwards them to a
    /// client as `ServerEvent::Token`). Without one, tokens are silently dropped.
    pub fn set_token_sink(&mut self, sink: TokenSink) {
        self.token_sink = sink;
    }

    /// Run this session under a delegation grant: tool calls are additionally restricted
    /// to the grant's tool set, consume its tool-call budget, and are denied when the
    /// grant is not active.
    #[cfg(feature = "collaboration-pack")]
    pub fn under_delegation(mut self, context: crate::delegation::DelegationContext) -> Self {
        self.delegation = Some(context);
        self
    }

    /// Delegation gate: returns a denial reason if the call is outside the active grant,
    /// consuming one tool-call from its budget on success. A no-op without the feature.
    #[cfg(feature = "collaboration-pack")]
    fn delegation_denial(&mut self, function_name: &str) -> Option<String> {
        self.delegation
            .as_mut()
            .and_then(|ctx| ctx.authorize(function_name).err().map(|e| e.to_string()))
    }

    #[cfg(not(feature = "collaboration-pack"))]
    fn delegation_denial(&mut self, _function_name: &str) -> Option<String> {
        None
    }

    /// Capture the session's resumable state for persistence across restarts.
    pub fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            task: self.task.clone(),
            system_prompt: self.system_prompt.clone(),
            allowed_tools: self.allowed_tools.clone(),
            transcript: self.transcript.clone(),
            audit: self.audit.clone(),
            state: self.state,
            turns: self.turns,
            pending: self.pending.iter().cloned().collect(),
            executed_call_ids: self.executed_call_ids.clone(),
        }
    }

    /// Rebuild a session from a checkpoint plus a freshly constructed model, registry,
    /// and executor. The conversation, audit, lifecycle state, and the executed-call
    /// set are restored, so resuming does not re-run already-executed side effects.
    pub fn restore(model: M, registry: ToolRegistry, executor: E, checkpoint: Checkpoint) -> Self {
        let tools = match &checkpoint.allowed_tools {
            Some(grants) => registry.schema_for(grants),
            None => registry.schema(),
        };
        Self {
            model,
            registry,
            executor,
            tools,
            system_prompt: checkpoint.system_prompt,
            allowed_tools: checkpoint.allowed_tools,
            task: checkpoint.task,
            transcript: checkpoint.transcript,
            audit: checkpoint.audit,
            state: checkpoint.state,
            turns: checkpoint.turns,
            empty_replies: 0,
            pending: checkpoint.pending.into_iter().collect(),
            executed_call_ids: checkpoint.executed_call_ids,
            token_sink: TokenSink::none(),
            streaming: true,
            #[cfg(feature = "collaboration-pack")]
            delegation: None,
            planning_only: false,
            todos: Vec::new(),
            proposed_plan: None,
            awaiting_plan_approval: false,
        }
    }

    /// Resume driving a restored session from where its checkpoint left off.
    pub async fn resume(&mut self) -> Result<AgentOutcome> {
        self.drive().await
    }

    /// Enter (or leave) Plan Mode. While on, side-effecting tools are withheld and the
    /// model is steered toward read-only research plus the two plan-control tools.
    pub fn set_planning_mode(&mut self, on: bool) {
        self.planning_only = on;
        // Nudge the model to actually plan: lay out todos, submit via exit_plan_mode, and do
        // nothing side-effecting before approval. Appended once (idempotent).
        if on && !self.system_prompt.contains("[PLAN_MODE]") {
            self.system_prompt.push_str(
                "\n\n[PLAN_MODE] 现在处于计划模式:先用 todo_write 列出步骤,再用 exit_plan_mode 提交\
                 计划等用户批准;批准前不要执行任何有副作用的操作(写文件、跑命令、外发)。只读查询可先做。",
            );
        }
    }

    /// The current todo list, as last rewritten by the model's `todo_write` tool.
    pub fn todos(&self) -> &[crate::todo::TodoItem] {
        &self.todos
    }

    /// Approve the proposed plan: leave planning mode and resume execution.
    pub async fn approve_plan(&mut self) -> Result<AgentOutcome> {
        if !self.awaiting_plan_approval {
            bail!("no plan is awaiting approval");
        }
        self.awaiting_plan_approval = false;
        self.planning_only = false;
        self.proposed_plan = None;
        self.transcript
            .push(ChatMessage::new("user", "计划已批准,按计划执行。"));
        self.drive().await
    }

    /// Reject the proposed plan: stay in planning mode, ask for a revised plan.
    pub async fn reject_plan(&mut self, reason: &str) -> Result<AgentOutcome> {
        if !self.awaiting_plan_approval {
            bail!("no plan is awaiting approval");
        }
        self.awaiting_plan_approval = false;
        self.transcript.push(ChatMessage::new(
            "user",
            format!("计划被拒绝:{reason}。请修改计划后再用 exit_plan_mode 提交。"),
        ));
        self.drive().await
    }

    pub fn state(&self) -> TaskState {
        self.state
    }

    pub fn audit(&self) -> &[DispatchRecord] {
        &self.audit
    }

    /// The id of the call currently awaiting approval, if the session is paused for one.
    /// `Approve`/`Deny` must echo this id back; the IPC layer rejects a mismatch so a
    /// stale or duplicated approval cannot authorize a different action.
    pub fn pending_approval_id(&self) -> Option<String> {
        if self.state == TaskState::AwaitingApproval {
            self.pending.front().map(|call| call.id.clone())
        } else {
            None
        }
    }

    /// Begin the task and run until the first pause or terminal state.
    pub async fn start(&mut self, task: &str) -> Result<AgentOutcome> {
        self.start_with_history(Vec::new(), task).await
    }

    /// Begin a task with prior conversation turns seeded before it, for multi-turn chat.
    /// `history` should be plain user/assistant text messages (no tool-call/tool messages),
    /// kept bounded by the caller so the prompt can't grow without limit.
    pub async fn start_with_history(
        &mut self,
        history: Vec<ChatMessage>,
        task: &str,
    ) -> Result<AgentOutcome> {
        if self.state != TaskState::Planning {
            bail!("session has already started");
        }
        self.task = task.to_owned();
        let mut transcript = Vec::with_capacity(history.len() + 2);
        transcript.push(ChatMessage::new("system", self.system_prompt.clone()));
        transcript.extend(history);
        transcript.push(ChatMessage::new("user", task));
        self.transcript = transcript;
        self.state = transition(self.state, TaskEvent::Start).map_err(anyhow::Error::msg)?;
        self.drive().await
    }

    /// Cancel the task from any non-terminal state.
    pub fn cancel(&mut self) -> Result<()> {
        self.state = transition(self.state, TaskEvent::Cancel).map_err(anyhow::Error::msg)?;
        Ok(())
    }

    /// Authorize and execute the pending approval-gated call, then continue.
    pub async fn approve(&mut self) -> Result<AgentOutcome> {
        if self.state != TaskState::AwaitingApproval {
            bail!("no tool call is awaiting approval");
        }
        let call = self
            .pending
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("approval state has no pending call"))?;

        // The human grant is the authorization, so execute directly rather than
        // re-running the gate (which would deny/re-prompt). Re-resolve the spec and
        // arguments so a malformed call still fails safely instead of panicking.
        let result = self.execute_authorized(&call).await;
        self.record_and_answer(&call, result);
        self.state =
            transition(self.state, TaskEvent::ApprovalGranted).map_err(anyhow::Error::msg)?;
        self.drive().await
    }

    /// Reject the pending approval-gated call, feed the rejection back, then continue.
    pub async fn deny(&mut self, reason: &str) -> Result<AgentOutcome> {
        if self.state != TaskState::AwaitingApproval {
            bail!("no tool call is awaiting approval");
        }
        let call = self
            .pending
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("approval state has no pending call"))?;
        let (tool, action) = self.tool_action(&call);
        self.audit.push(DispatchRecord {
            call_id: call.id.clone(),
            tool,
            action,
            decision: "denied_by_approver".into(),
            detail: reason.to_owned(),
        });
        self.transcript.push(ChatMessage::tool_result(
            &call.id,
            json!({ "ok": false, "denied": reason }).to_string(),
        ));
        self.state =
            transition(self.state, TaskEvent::ApprovalDenied).map_err(anyhow::Error::msg)?;
        self.drive().await
    }

    /// Core loop: drain pending tool calls, then fetch model turns, until the session
    /// pauses for approval, the model finalizes, or the turn budget is exhausted.
    async fn drive(&mut self) -> Result<AgentOutcome> {
        loop {
            while let Some(call) = self.pending.front().cloned() {
                // Restart anti-replay: a call that already executed (per the restored
                // checkpoint, or a duplicated id) is never run a second time.
                if self.executed_call_ids.iter().any(|id| id == &call.id) {
                    self.pending.pop_front();
                    let (tool, action) = self.tool_action(&call);
                    self.audit.push(DispatchRecord {
                        call_id: call.id.clone(),
                        tool,
                        action,
                        decision: "skipped_replay".into(),
                        detail: "already executed (anti-replay)".into(),
                    });
                    self.transcript.push(ChatMessage::tool_result(
                        &call.id,
                        json!({ "ok": true, "replayed": true }).to_string(),
                    ));
                    continue;
                }
                // An active skill restricts callable tools to its grant set, even
                // though non-granted tools remain registered.
                if let Some(allowed) = &self.allowed_tools
                    && !allowed.iter().any(|g| g == &call.function.name)
                {
                    self.pending.pop_front();
                    self.record_dispatch(
                        &call,
                        Dispatch::Denied {
                            reason: format!(
                                "tool {:?} is not granted by the active skill",
                                call.function.name
                            ),
                        },
                    );
                    continue;
                }
                // Delegation gate: restrict to the grant's tool set/budget/status.
                if let Some(reason) = self.delegation_denial(&call.function.name) {
                    self.pending.pop_front();
                    self.record_dispatch(&call, Dispatch::Denied { reason });
                    continue;
                }
                // Plan-Mode control tools are handled inside the loop and never routed
                // to an executor. Parse arguments like `execute_authorized` does.
                let parsed_args = if call.function.arguments.trim().is_empty() {
                    Ok(Value::Object(serde_json::Map::new()))
                } else {
                    serde_json::from_str::<Value>(&call.function.arguments)
                };
                if call.function.name == "todo_write" {
                    self.pending.pop_front();
                    let dispatch = match &parsed_args {
                        Ok(args) => match parse_todo_write_args(args) {
                            Ok(todos) => {
                                self.todos = todos;
                                Dispatch::Executed {
                                    result: json!({ "ok": true, "todos": self.todos }),
                                }
                            }
                            Err(reason) => Dispatch::Denied { reason },
                        },
                        Err(error) => Dispatch::Denied {
                            reason: format!("arguments are not valid JSON: {error}"),
                        },
                    };
                    self.record_dispatch(&call, dispatch);
                    continue;
                }
                if call.function.name == "exit_plan_mode" {
                    self.pending.pop_front();
                    let plan = parsed_args
                        .ok()
                        .as_ref()
                        .and_then(|args| args.get("plan"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    self.proposed_plan = Some(plan.clone());
                    self.awaiting_plan_approval = true;
                    let (tool, action) = self.tool_action(&call);
                    self.audit.push(DispatchRecord {
                        call_id: call.id.clone(),
                        tool,
                        action,
                        decision: "executed".into(),
                        detail: "plan proposed".into(),
                    });
                    self.transcript.push(ChatMessage::tool_result(
                        &call.id,
                        json!({ "ok": true, "plan_submitted": true }).to_string(),
                    ));
                    return Ok(AgentOutcome::PlanProposed {
                        plan,
                        todos: self.todos.clone(),
                        state: self.state,
                        audit: self.audit.clone(),
                    });
                }
                // Plan-mode gate: while planning, withhold side-effecting tools until the
                // plan is approved. Read-only tools and the control tools still run.
                if self.planning_only {
                    if let Some(spec) = self.registry.get(&call.function.name)
                        && spec.is_side_effecting()
                    {
                        self.pending.pop_front();
                        self.record_dispatch(
                            &call,
                            Dispatch::Denied {
                                reason: "处于计划模式:先用 exit_plan_mode 提交计划并获批准后再执行有副作用的操作".into(),
                            },
                        );
                        continue;
                    }
                }
                let dispatch =
                    dispatch_tool_call(&call.function, &self.registry, &self.executor, None).await;
                if let Dispatch::NeedsApproval { card } = dispatch {
                    let (tool, action) = self.tool_action(&call);
                    self.audit.push(DispatchRecord {
                        call_id: call.id.clone(),
                        tool,
                        action,
                        decision: "needs_approval".into(),
                        detail: card.reasons.join("; "),
                    });
                    self.state = transition(self.state, TaskEvent::RequestApproval)
                        .map_err(anyhow::Error::msg)?;
                    // Leave the call at the front for approve/deny to resolve.
                    return Ok(self.awaiting(card));
                }
                self.pending.pop_front();
                self.record_dispatch(&call, dispatch);
            }

            if self.turns >= MAX_TURNS {
                return Ok(self.failed(format!("agent exceeded {MAX_TURNS} turns")));
            }
            self.turns += 1;
            // Bound the running transcript so a long tool-calling loop can't overflow the model
            // context (Claude Code's clear-old-tool-uses idea).
            self.bound_transcript();
            let turn = if self.streaming {
                self.model
                    .complete_streaming(&self.transcript, &self.tools, self.token_sink.clone())
                    .await?
            } else {
                self.model.complete(&self.transcript, &self.tools).await?
            };

            if turn.tool_calls.is_empty() {
                let response = turn.content.unwrap_or_default();
                // Reasoning-only turn: the model "thought" but produced no answer. Don't surface
                // raw reasoning — nudge it to finalize and continue (bounded), so it auto-executes
                // to a clean answer instead of leaving the user with nothing or a thinking dump.
                if response.trim().is_empty() {
                    if self.empty_replies < MAX_EMPTY_REPLIES {
                        self.empty_replies += 1;
                        self.transcript.push(ChatMessage::new(
                            "user",
                            "请直接给出最终回答,不要只输出思考过程。",
                        ));
                        continue;
                    }
                    self.state =
                        transition(self.state, TaskEvent::Verify).map_err(anyhow::Error::msg)?;
                    return Ok(self.responded(
                        "(模型只输出了思考、没有给出最终回答,请重试或换个问法。)".to_owned(),
                    ));
                }
                self.empty_replies = 0;
                self.state =
                    transition(self.state, TaskEvent::Verify).map_err(anyhow::Error::msg)?;
                return Ok(self.responded(response));
            }

            self.transcript
                .push(ChatMessage::assistant_tool_calls(turn.tool_calls.clone()));
            self.pending = turn.tool_calls.into();
        }
    }

    async fn execute_authorized(&self, call: &WireToolCall) -> Dispatch {
        let Some(spec) = self.registry.get(&call.function.name) else {
            return Dispatch::Denied {
                reason: format!("unknown tool {:?}", call.function.name),
            };
        };
        let parameters = if call.function.arguments.trim().is_empty() {
            Value::Object(serde_json::Map::new())
        } else {
            match serde_json::from_str::<Value>(&call.function.arguments) {
                Ok(value) => value,
                Err(error) => {
                    return Dispatch::Denied {
                        reason: format!("arguments are not valid JSON: {error}"),
                    };
                }
            }
        };
        match self
            .executor
            .execute(&spec.tool, &spec.action, &parameters)
            .await
        {
            Ok(result) => Dispatch::Executed { result },
            Err(error) => Dispatch::Failed { error },
        }
    }

    /// Record the audit entry and tool-result message for a resolved approval.
    fn record_and_answer(&mut self, call: &WireToolCall, dispatch: Dispatch) {
        let (tool, action) = self.tool_action(call);
        let (decision, detail, payload) = match dispatch {
            Dispatch::Executed { result } => (
                "executed_after_approval",
                String::new(),
                json!({ "ok": true, "result": result }),
            ),
            Dispatch::Denied { reason } => (
                "denied",
                reason.clone(),
                json!({ "ok": false, "denied": reason }),
            ),
            Dispatch::Failed { error } => (
                "failed",
                error.clone(),
                json!({ "ok": false, "error": error }),
            ),
            Dispatch::NeedsApproval { .. } => (
                "failed",
                "re-approval unexpected".to_owned(),
                json!({ "ok": false, "error": "re-approval unexpected" }),
            ),
        };
        self.append_result(&call.id, tool, action, decision, detail, payload);
    }

    /// Record the audit entry and tool-result message for a gate-resolved call.
    fn record_dispatch(&mut self, call: &WireToolCall, dispatch: Dispatch) {
        let (tool, action) = self.tool_action(call);
        let (decision, detail, payload) = match dispatch {
            Dispatch::Executed { result } => (
                "executed",
                String::new(),
                json!({ "ok": true, "result": result }),
            ),
            Dispatch::Denied { reason } => (
                "denied",
                reason.clone(),
                json!({ "ok": false, "denied": reason }),
            ),
            Dispatch::Failed { error } => (
                "failed",
                error.clone(),
                json!({ "ok": false, "error": error }),
            ),
            Dispatch::NeedsApproval { .. } => unreachable!("approval is handled before recording"),
        };
        self.append_result(&call.id, tool, action, decision, detail, payload);
    }

    /// Push the audit record and the tool-result message, scanning the result for
    /// inbound prompt injection (recorded as a flag) and framing it as untrusted data
    /// before it re-enters the model context.
    fn append_result(
        &mut self,
        call_id: &str,
        tool: String,
        action: String,
        decision: &str,
        detail: String,
        payload: Value,
    ) {
        let payload_str = payload.to_string();
        if decision.starts_with("executed") {
            self.executed_call_ids.push(call_id.to_owned());
        }
        self.audit.push(DispatchRecord {
            call_id: call_id.to_owned(),
            tool: tool.clone(),
            action: action.clone(),
            decision: decision.into(),
            detail,
        });
        let findings = crate::injection_guard::scan_injection(&payload_str);
        if !findings.is_empty() {
            let kinds: Vec<&str> = findings.iter().map(|f| f.kind.as_str()).collect();
            self.audit.push(DispatchRecord {
                call_id: call_id.to_owned(),
                tool,
                action,
                decision: "injection_flagged".into(),
                detail: kinds.join(", "),
            });
        }
        let framed = crate::injection_guard::frame_untrusted(&payload_str);
        self.transcript
            .push(ChatMessage::tool_result(call_id, framed));
    }

    fn tool_action(&self, call: &WireToolCall) -> (String, String) {
        self.registry
            .get(&call.function.name)
            .map(|spec| (spec.tool.clone(), spec.action.clone()))
            .unwrap_or_else(|| (call.function.name.clone(), String::new()))
    }

    /// Keep the running transcript under a token budget during a long tool-calling loop by
    /// dropping the **oldest complete tool-call group** (an assistant message carrying
    /// `tool_calls` plus the `tool` result messages that follow it). Removing whole groups
    /// preserves assistant/tool pairing, which the chat API requires. The system prompt and
    /// the original user turn are never removed.
    fn bound_transcript(&mut self) {
        // Headroom under the 128k model context (leaves room for the next answer).
        const MAX_TRANSCRIPT_TOKENS: usize = 100_000;
        loop {
            if crate::conversation::estimate_tokens(&self.transcript) <= MAX_TRANSCRIPT_TOKENS {
                return;
            }
            // First assistant turn that carries tool calls (skip system + initial user).
            let Some(start) = self
                .transcript
                .iter()
                .position(|m| !m.tool_calls.is_empty())
            else {
                return; // nothing trimmable (no tool groups)
            };
            let mut end = start + 1;
            while end < self.transcript.len() && self.transcript[end].role == "tool" {
                end += 1;
            }
            self.transcript.drain(start..end);
            // Don't strip the conversation down past system + user + one exchange.
            if self.transcript.len() <= 3 {
                return;
            }
        }
    }

    fn responded(&self, response: String) -> AgentOutcome {
        AgentOutcome::Responded {
            response,
            state: self.state,
            audit: self.audit.clone(),
        }
    }

    fn awaiting(&self, card: ApprovalCard) -> AgentOutcome {
        AgentOutcome::AwaitingApproval {
            card,
            state: self.state,
            audit: self.audit.clone(),
        }
    }

    fn failed(&self, reason: String) -> AgentOutcome {
        AgentOutcome::Failed {
            reason,
            state: self.state,
            audit: self.audit.clone(),
        }
    }
}

/// Register the two Plan-Mode control tools so the model may emit them. They are
/// intercepted in-session; capability is read-only (no executor, no side effect).
pub fn register_plan_control_tools(registry: &mut ToolRegistry) {
    let read_only = Some(agent_core::ConnectorCapability::read_only());
    registry.register(ToolSpec {
        function_name: "todo_write".into(),
        tool: "plan".into(),
        action: "todo_write".into(),
        description: "维护任务清单:每次传入完整的 todos 数组(content + status: pending/in_progress/completed)。多步任务必先用它列计划。".into(),
        capability: read_only,
        uses_workspace: false,
        parameters_schema: serde_json::json!({"type":"object","properties":{"todos":{"type":"array","items":{"type":"object","properties":{"content":{"type":"string"},"status":{"type":"string","enum":["pending","in_progress","completed"]}},"required":["content","status"]}}},"required":["todos"]}),
    });
    registry.register(ToolSpec {
        function_name: "exit_plan_mode".into(),
        tool: "plan".into(),
        action: "exit_plan_mode".into(),
        description: "把计划提交给用户审批。plan 为 markdown 计划正文。用户批准后才会执行有副作用的步骤。".into(),
        capability: read_only,
        uses_workspace: false,
        parameters_schema: serde_json::json!({"type":"object","properties":{"plan":{"type":"string"}},"required":["plan"]}),
    });
}
