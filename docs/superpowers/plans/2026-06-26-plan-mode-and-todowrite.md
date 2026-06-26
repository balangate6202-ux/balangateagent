# Plan Mode + TodoWrite Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Borrow Claude Code's Plan Mode + TodoWrite so the agent **proposes a plan (a todo list + prose), the human approves, then it executes** — applied first to 对话, with the shared core reused later by the 工作流 canvas.

**Architecture:** A pure `todo` data model in `agent-runtime`; two **control-plane tools** the model can call — `todo_write` (rewrite the todo list) and `exit_plan_mode` (submit the plan for approval) — intercepted inside `AgentSession` (they mutate session state, never reach an executor). A `planning_only` session flag gates out side-effectful tools while planning (read-only tools stay allowed, mirroring CC). A new `AgentOutcome::PlanProposed` carries the plan + todos to the UI; `approve_plan()` clears planning mode and resumes the drive loop; `reject_plan()` cancels. agent-ui's 对话 gets a plan-mode toggle, a plan-approval card, and live todo rendering. A final task adds CC-style microcompact (bounding oversized tool results) to stop the recurring context overflows.

**Tech Stack:** Rust (agent-runtime, agent-ui/Tauri), Preact/htm frontend (vendored, no build), serde_json.

---

## File Structure

- **Create `crates/agent-runtime/src/todo.rs`** — `TodoStatus`, `TodoItem`, `TodoList`, and `parse_todo_write_args` (turns the model's `{todos:[{content,status}]}` into `Vec<TodoItem>`). Pure data + parsing, unit-tested.
- **Modify `crates/agent-runtime/src/agent.rs`** — `AgentOutcome::PlanProposed`; session fields `planning_only`, `todos`, `proposed_plan`, `awaiting_plan_approval`; intercept the two control tools in the drive loop; plan-mode side-effect gating; `set_planning_mode`, `approve_plan`, `reject_plan`, `todos()` accessors.
- **Modify `crates/agent-runtime/src/lib.rs`** — export `todo::{TodoItem, TodoStatus, TodoList}`.
- **Modify `crates/agent-runtime/src/dispatch.rs`** — add `is_side_effecting()` helper on `ToolSpec` (capability-derived), used by plan-mode gating. (Capability stays kernel-owned — this only reads it.)
- **Modify `crates/agent-ui/src/main.rs`** — register the two control tools in the chat registry; `chat` accepts a `plan_mode` flag and seeds `set_planning_mode`; handle `PlanProposed`; `approve_plan`/`reject_plan` Tauri commands; keep the proposed-plan session alive in `AppState`.
- **Modify `crates/agent-ui/frontend/app/chat.js`** — plan-mode toggle, plan-approval card (todos + prose + 批准/拒绝), todo list rendering.
- **Modify `crates/agent-ui/frontend/app/i18n.js` + `styles.css`** — strings + styles for plan card / todos / toggle.
- **Modify `crates/agent-runtime/src/conversation.rs` (Task 6)** — `bound_tool_result(value, max_chars)` used by the chat executor wrapper to cap oversized tool outputs (microcompact safety net).

---

## Task 1: Todo data model (`todo.rs`)

**Files:**
- Create: `crates/agent-runtime/src/todo.rs`
- Modify: `crates/agent-runtime/src/lib.rs`

- [ ] **Step 1: Write the failing test**

Add to a new `crates/agent-runtime/src/todo.rs` (tests at bottom):

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_todo_write_args_assigning_ids_and_status() {
        let args = json!({"todos": [
            {"content": "查 K 线", "status": "in_progress"},
            {"content": "算指标", "status": "pending"}
        ]});
        let todos = parse_todo_write_args(&args).expect("parses");
        assert_eq!(todos.len(), 2);
        assert_eq!(todos[0].id, "t0");
        assert_eq!(todos[0].status, TodoStatus::InProgress);
        assert_eq!(todos[1].content, "算指标");
        assert_eq!(todos[1].status, TodoStatus::Pending);
    }

    #[test]
    fn parse_rejects_missing_todos_array() {
        assert!(parse_todo_write_args(&json!({})).is_err());
    }

    #[test]
    fn unknown_status_defaults_to_pending() {
        let args = json!({"todos": [{"content": "x", "status": "weird"}]});
        let todos = parse_todo_write_args(&args).unwrap();
        assert_eq!(todos[0].status, TodoStatus::Pending);
    }
}
```

- [ ] **Step 2: Run it to confirm it fails**

Run: `cargo test -p agent-runtime --release todo::`
Expected: FAIL — `todo` module / `parse_todo_write_args` not found.

- [ ] **Step 3: Implement the model + parser**

Top of `crates/agent-runtime/src/todo.rs`:

```rust
//! Todo list model for Plan Mode (borrowed from Claude Code's TodoWrite). The model
//! rewrites the whole list each call; ids are assigned positionally. Pure data — carries
//! no capability/risk and never reaches an executor.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: TodoStatus,
}

pub type TodoList = Vec<TodoItem>;

/// Parse the model's `todo_write` arguments `{todos:[{content,status}]}` into a list,
/// assigning positional ids (`t0`, `t1`, …). Unknown/missing status defaults to pending.
pub fn parse_todo_write_args(args: &Value) -> Result<TodoList, String> {
    let items = args
        .get("todos")
        .and_then(Value::as_array)
        .ok_or("todo_write requires a \"todos\" array")?;
    Ok(items
        .iter()
        .enumerate()
        .map(|(index, item)| TodoItem {
            id: format!("t{index}"),
            content: item
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            status: match item.get("status").and_then(Value::as_str) {
                Some("in_progress") => TodoStatus::InProgress,
                Some("completed") => TodoStatus::Completed,
                _ => TodoStatus::Pending,
            },
        })
        .collect())
}
```

Add to `crates/agent-runtime/src/lib.rs` core base section (next to `pub mod conversation;`):

```rust
pub mod todo;
```

and in the re-exports:

```rust
pub use todo::{parse_todo_write_args, TodoItem, TodoList, TodoStatus};
```

- [ ] **Step 4: Run tests to confirm pass**

Run: `cargo test -p agent-runtime --release todo::`
Expected: PASS (3 tests).

- [ ] **Step 5: Commit**

```bash
git add crates/agent-runtime/src/todo.rs crates/agent-runtime/src/lib.rs
git commit -m "feat: todo list model + todo_write arg parser (Plan Mode foundation)"
```

---

## Task 2: Plan Mode + control tools in `AgentSession`

**Files:**
- Modify: `crates/agent-runtime/src/agent.rs`
- Modify: `crates/agent-runtime/src/dispatch.rs`

**Context:** `AgentSession::drive()` loops: it asks the model, then for each returned tool call runs the policy gate (`evaluate_invocation`) and executor. Plan Mode adds: (a) two control tools handled *before* the gate/executor (`todo_write`, `exit_plan_mode`); (b) while `planning_only`, side-effecting tools are refused with a tool-result note instead of executing; (c) `exit_plan_mode` ends the turn with `AgentOutcome::PlanProposed`. The two control tools must be registered by the caller (Task 3) so the model is allowed to emit them.

- [ ] **Step 1: Write the failing test**

Add to `agent.rs` tests (the module already has `ScriptedModel`-based tests; mirror them):

```rust
#[tokio::test]
async fn plan_mode_proposes_plan_then_executes_on_approval() {
    // Model turn 1: set todos + exit plan mode. Turn 2 (after approval): a write tool.
    let model = ScriptedModel::new(vec![
        // turn 1: two tool calls — todo_write then exit_plan_mode
        scripted_tool_turn(&[
            ("todo_write", json!({"todos":[{"content":"做事","status":"pending"}]})),
            ("exit_plan_mode", json!({"plan":"1. 做事"})),
        ]),
        scripted_text_turn("完成"),
    ]);
    let mut registry = ToolRegistry::new();
    register_plan_control_tools(&mut registry); // helper added in this task
    let mut session = AgentSession::new(model, registry, NoopExecutor);
    session.set_planning_mode(true);
    let outcome = session.start("做点有副作用的事").await.unwrap();
    match outcome {
        AgentOutcome::PlanProposed { plan, todos, .. } => {
            assert!(plan.contains("做事"));
            assert_eq!(todos.len(), 1);
        }
        other => panic!("expected PlanProposed, got {other:?}"),
    }
    let resumed = session.approve_plan().await.unwrap();
    assert!(matches!(resumed, AgentOutcome::Responded { .. }));
}
```

(If `scripted_tool_turn`/`scripted_text_turn`/`NoopExecutor` helpers don't exist in the test module, add minimal versions next to the existing test scaffolding — a `ScriptedModel` that returns canned `AssistantTurn`s and an executor whose `execute` returns `Ok(json!({"ok":true}))`.)

- [ ] **Step 2: Run it to confirm it fails**

Run: `cargo test -p agent-runtime --release plan_mode_proposes_plan`
Expected: FAIL — `set_planning_mode`/`approve_plan`/`PlanProposed`/`register_plan_control_tools` not found.

- [ ] **Step 3: Add the `PlanProposed` outcome + side-effect helper**

In `agent.rs`, extend the enum:

```rust
    PlanProposed {
        plan: String,
        todos: Vec<crate::todo::TodoItem>,
        state: TaskState,
        audit: Vec<DispatchRecord>,
    },
```

Add `PlanProposed` to the `audit()` match arm so it returns its `audit`.

In `dispatch.rs`, add a capability-derived helper on `ToolSpec`:

```rust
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
```

- [ ] **Step 4: Add session fields + methods + control-tool interception**

Add fields to `AgentSession` (and initialize in `build()` and `restore()`):

```rust
    planning_only: bool,
    todos: Vec<crate::todo::TodoItem>,
    proposed_plan: Option<String>,
    awaiting_plan_approval: bool,
```

`build()` / `restore()` init: `planning_only: false, todos: Vec::new(), proposed_plan: None, awaiting_plan_approval: false`.

Add methods:

```rust
    pub fn set_planning_mode(&mut self, on: bool) {
        self.planning_only = on;
    }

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
        self.transcript.push(ChatMessage::new(
            "user",
            "计划已批准,按计划执行。",
        ));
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
```

In the `drive()` loop, where each pending tool call is handled, **intercept the control tools first** (before the gate/executor). Insert at the top of the per-call handling:

```rust
            // Control-plane tools: handled in-session, never routed to an executor.
            if call.function.name == "todo_write" {
                let args = parse_tool_args(&call); // existing arg-parse path in this file
                match crate::todo::parse_todo_write_args(&args) {
                    Ok(todos) => self.todos = todos,
                    Err(error) => { self.answer_tool(&call, json!({"error": error})); continue; }
                }
                self.record(&call, "executed", "todo updated");
                self.answer_tool(&call, json!({"ok": true, "todos": self.todos}));
                continue;
            }
            if call.function.name == "exit_plan_mode" {
                let plan = parse_tool_args(&call)
                    .get("plan").and_then(Value::as_str).unwrap_or_default().to_owned();
                self.proposed_plan = Some(plan.clone());
                self.awaiting_plan_approval = true;
                self.record(&call, "executed", "plan proposed");
                return Ok(AgentOutcome::PlanProposed {
                    plan,
                    todos: self.todos.clone(),
                    state: self.state,
                    audit: self.audit.clone(),
                });
            }
            // Plan-mode gate: withhold side-effecting tools until the plan is approved.
            if self.planning_only {
                if let Some(spec) = self.registry.get(&call.function.name) {
                    if spec.is_side_effecting() {
                        self.record(&call, "denied", "plan mode: propose via exit_plan_mode first");
                        self.answer_tool(&call, json!({
                            "denied": "处于计划模式,先用 exit_plan_mode 提交计划并获批准后再执行有副作用的操作"
                        }));
                        continue;
                    }
                }
            }
```

> Names `parse_tool_args`, `answer_tool`/`record_and_answer`, `record`, `registry.get` are the existing in-file helpers — match their real names when implementing (read the surrounding `drive`/`approve` code). If `registry.get(name)` does not exist, add `pub fn get(&self, function_name: &str) -> Option<&ToolSpec>` to `ToolRegistry` in `dispatch.rs`.

Add a free helper near the bottom of `agent.rs` (used by tests + Task 3):

```rust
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
        parameters_schema: serde_json::json!({
            "type":"object",
            "properties":{"todos":{"type":"array","items":{"type":"object",
                "properties":{"content":{"type":"string"},"status":{"type":"string","enum":["pending","in_progress","completed"]}},
                "required":["content","status"]}}},
            "required":["todos"]
        }),
    });
    registry.register(ToolSpec {
        function_name: "exit_plan_mode".into(),
        tool: "plan".into(),
        action: "exit_plan_mode".into(),
        description: "把计划提交给用户审批。plan 为 markdown 计划正文。用户批准后才会执行有副作用的步骤。".into(),
        capability: read_only,
        uses_workspace: false,
        parameters_schema: serde_json::json!({
            "type":"object","properties":{"plan":{"type":"string"}},"required":["plan"]
        }),
    });
}
```

- [ ] **Step 5: Run tests to confirm pass**

Run: `cargo test -p agent-runtime --release` (plan-mode test + the full suite — nothing regressed).
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git add crates/agent-runtime/src/agent.rs crates/agent-runtime/src/dispatch.rs
git commit -m "feat: Plan Mode in AgentSession (todo_write/exit_plan_mode + PlanProposed + approve/reject)"
```

---

## Task 3: Wire Plan Mode into agent-ui 对话 (backend)

**Files:**
- Modify: `crates/agent-ui/src/main.rs`

**Context:** `chat(message)` builds a fresh `AgentSession` per call. For Plan Mode we (a) register the control tools, (b) accept a `plan_mode` flag, (c) on `PlanProposed` keep the session alive in `AppState` so `approve_plan`/`reject_plan` can resume it, and (d) return a structured reply the frontend can render (plan card vs plain text). There is already a held `session: Mutex<Option<HostSession>>` used by the 工作流 path — reuse a separate `chat_session: Mutex<Option<HostSession>>` so 对话 and 工作流 don't collide.

- [ ] **Step 1: Add a held chat session + register control tools**

In `AppState` add:

```rust
    /// 对话 session kept alive only while a proposed plan awaits approval.
    chat_session: Mutex<Option<HostSession>>,
```

Initialize `chat_session: Mutex::new(None)` in the `manage(AppState { .. })` block.

In `build_chat_registry()` (after the existing tools), register the control tools:

```rust
    agent_runtime::register_plan_control_tools(&mut registry);
```

- [ ] **Step 2: Make `chat` plan-aware**

Change the command signature and body:

```rust
#[tauri::command]
async fn chat(
    state: State<'_, AppState>,
    message: String,
    plan_mode: bool,
) -> Result<Value, String> {
    if !state.model_ready.load(Ordering::Relaxed) {
        return Ok(json!({"kind": "text", "text": "模型还在加载中,请稍候几秒再发送。"}));
    }
    let model = LlamaProvider::new(&state.model_endpoint, &state.model_label, 0.3);
    let web_search = WebSearch::new(vec![Box::new(SearxngProvider::new(
        searxng_endpoint(),
        searxng_engines(),
    ))]);
    let mut executor = CompositeExecutor::new()
        .route("clock", ClockExecutor)
        .route("web", SearchExecutor::new(web_search));
    let mut registry = build_chat_registry();
    {
        let mcp = state.mcp.lock().await;
        for conn in mcp.iter() {
            register_mcp_tools(&mut registry, &conn.server_id, &conn.tools, &conn.catalog);
            executor = executor.route(
                conn.server_id.clone(),
                McpExecutor::new(conn.server_id.clone(), conn.transport.clone()),
            );
        }
    }
    let mut session = AgentSession::new(model, registry, executor);
    session.set_streaming(false);
    session.set_planning_mode(plan_mode);
    let history = state.chat_history.lock().await.clone();
    let outcome = session
        .start_with_history(history, &message)
        .await
        .map_err(|e| e.to_string())?;
    finish_chat_turn(&state, session, &message, outcome).await
}
```

- [ ] **Step 3: Add the outcome→reply translator + approve/reject commands + record helper**

```rust
/// Translate an outcome into the frontend reply and persist memory. On `PlanProposed`,
/// keep the session alive for approval; otherwise record the exchange + compact.
async fn finish_chat_turn(
    state: &State<'_, AppState>,
    session: HostSession,
    message: &str,
    outcome: AgentOutcome,
) -> Result<Value, String> {
    match outcome {
        AgentOutcome::PlanProposed { plan, todos, .. } => {
            *state.chat_session.lock().await = Some(session);
            Ok(json!({"kind": "plan", "plan": plan, "todos": todos}))
        }
        AgentOutcome::Responded { response, .. } => {
            record_chat_exchange(state, message, &response).await;
            Ok(json!({"kind": "text", "text": response}))
        }
        AgentOutcome::AwaitingApproval { .. } => {
            Ok(json!({"kind": "text", "text": "这个请求需要有副作用的操作,请在「工作流」视图中执行。"}))
        }
        AgentOutcome::Failed { reason, .. } => Err(reason),
    }
}

async fn record_chat_exchange(state: &State<'_, AppState>, message: &str, reply: &str) {
    let user_turn = ChatMessage::new("user", message);
    let assistant_turn = ChatMessage::new("assistant", reply);
    {
        let mut history = state.chat_history.lock().await;
        history.push(user_turn.clone());
        history.push(assistant_turn.clone());
    }
    let _ = state.conversation.append_turn(&user_turn, &assistant_turn);
    compact_chat_if_needed(state).await;
}

#[tauri::command]
async fn approve_plan(state: State<'_, AppState>) -> Result<Value, String> {
    let mut guard = state.chat_session.lock().await;
    let mut session = guard.take().ok_or("no plan awaiting approval")?;
    let outcome = session.approve_plan().await.map_err(|e| e.to_string())?;
    drop(guard);
    // The approved-plan turn has no single user message; record under a synthetic marker.
    finish_chat_turn(&state, session, "(已批准计划)", outcome).await
}

#[tauri::command]
async fn reject_plan(state: State<'_, AppState>, reason: String) -> Result<Value, String> {
    let mut guard = state.chat_session.lock().await;
    let mut session = guard.take().ok_or("no plan awaiting approval")?;
    let outcome = session.reject_plan(&reason).await.map_err(|e| e.to_string())?;
    drop(guard);
    finish_chat_turn(&state, session, "(已拒绝计划)", outcome).await
}
```

Note: the existing `chat` body that pushed history inline is now replaced by `record_chat_exchange` (called from `finish_chat_turn`). Remove the old inline history-push block.

- [ ] **Step 4: Register the new commands**

In `tauri::generate_handler![ ... ]` add `approve_plan, reject_plan`.

- [ ] **Step 5: Build**

Run: `cargo build --release --manifest-path crates/agent-ui/Cargo.toml`
Expected: Finished, no errors.

- [ ] **Step 6: Commit**

```bash
git add crates/agent-ui/src/main.rs
git commit -m "feat(ui): plan-aware chat command + approve_plan/reject_plan"
```

---

## Task 4: 对话 frontend — plan toggle, plan card, todos

**Files:**
- Modify: `crates/agent-ui/frontend/app/chat.js`
- Modify: `crates/agent-ui/frontend/app/i18n.js`
- Modify: `crates/agent-ui/frontend/styles.css`

**Context:** `chat` now returns `{kind:"text"|"plan", ...}`. The view needs: a 计划模式 toggle (passed as `plan_mode`), rendering of a plan card (prose + todo list) with 批准/拒绝 buttons that call `approve_plan`/`reject_plan`, and showing the follow-up reply after approval. Text only via interpolation (never innerHTML).

- [ ] **Step 1: i18n strings**

In `i18n.js` add to both `zh` and `en` maps:

```js
    // zh
    plan_mode: "计划模式", plan_title: "建议的计划", approve_plan: "批准执行", reject_plan: "拒绝",
    reject_reason: "说说哪里要改…", todo_pending: "待办", todo_in_progress: "进行中", todo_done: "完成",
```
```js
    // en
    plan_mode: "Plan mode", plan_title: "Proposed plan", approve_plan: "Approve", reject_plan: "Reject",
    reject_reason: "What should change…", todo_pending: "To do", todo_in_progress: "In progress", todo_done: "Done",
```

- [ ] **Step 2: Plan-mode toggle + plan-aware send**

In `chat.js`, add `const [planMode, setPlanMode] = useState(false);`. Change `send()` to pass the flag and branch on `kind`:

```js
  async function send() {
    const text2 = text.trim();
    if (!text2 || busy) return;
    setLog((l) => [...l, { id: uid(), role: "user", body: text2 }]);
    setText("");
    setBusy(true);
    try {
      const reply = await invoke("chat", { message: text2, planMode });
      appendReply(reply);
    } catch (error) {
      setLog((l) => [...l, { id: uid(), role: "error", body: String(error) }]);
    } finally {
      setBusy(false);
    }
  }

  function appendReply(reply) {
    if (reply && reply.kind === "plan") {
      setLog((l) => [...l, { id: uid(), role: "plan", plan: reply.plan, todos: reply.todos || [] }]);
    } else {
      setLog((l) => [...l, { id: uid(), role: "assistant", body: (reply && reply.text) || "(空回复)" }]);
    }
  }

  async function decide(approved, reason) {
    setBusy(true);
    try {
      const reply = approved
        ? await invoke("approve_plan")
        : await invoke("reject_plan", { reason: reason || "" });
      appendReply(reply);
    } catch (error) {
      setLog((l) => [...l, { id: uid(), role: "error", body: String(error) }]);
    } finally {
      setBusy(false);
    }
  }
```

- [ ] **Step 3: Render plan card + todos + toggle**

In the `log.map(...)` render, handle the `plan` role:

```js
        ${log.map((m) =>
          m.role === "plan"
            ? html`
                <div class="plan-card" key=${m.id}>
                  <div class="plan-head">${t("plan_title")}</div>
                  <div class="plan-body">${m.plan}</div>
                  <ul class="todos">
                    ${(m.todos || []).map(
                      (td) => html`<li class=${"todo " + td.status} key=${td.id}>
                        <span class="dot"></span>${td.content}
                      </li>`,
                    )}
                  </ul>
                  <div class="plan-actions">
                    <button onClick=${() => decide(true)}>${t("approve_plan")}</button>
                    <button class="reject" onClick=${() => decide(false, prompt(t("reject_reason")) || "")}>
                      ${t("reject_plan")}
                    </button>
                  </div>
                </div>
              `
            : html`<div class=${"bubble " + m.role} key=${m.id}><span class="body">${m.body}</span></div>`,
        )}
```

Add the toggle next to the composer (before the textarea or in `.chat-top`):

```js
      <label class="plan-toggle">
        <input type="checkbox" checked=${planMode} onChange=${(e) => setPlanMode(e.target.checked)} />
        ${t("plan_mode")}
      </label>
```

- [ ] **Step 4: Styles**

Append to `styles.css`:

```css
.plan-card { align-self: flex-start; max-width: 88%; background: #1f2233; border: 1px solid #3b4566; border-radius: 12px; padding: 10px 12px; }
.plan-head { font-weight: 700; color: var(--accent); margin-bottom: 6px; }
.plan-body { white-space: pre-wrap; word-break: break-word; line-height: 1.5; }
.todos { list-style: none; padding: 0; margin: 8px 0; }
.todo { display: flex; align-items: center; gap: 8px; padding: 2px 0; }
.todo .dot { width: 8px; height: 8px; border-radius: 50%; background: var(--muted); }
.todo.in_progress .dot { background: var(--warn); }
.todo.completed .dot { background: var(--ok); }
.todo.completed { color: var(--muted); text-decoration: line-through; }
.plan-actions { display: flex; gap: 8px; margin-top: 8px; }
.plan-actions .reject { background: var(--bad); }
.plan-toggle { display: inline-flex; align-items: center; gap: 4px; font-size: 12px; color: var(--muted); }
```

- [ ] **Step 5: Syntax check + manual verify**

Run: `node --check crates/agent-ui/frontend/app/chat.js`
Expected: no output (valid).
Then rebuild + relaunch the app, turn on 计划模式, ask a multi-step request (e.g. "把工作区里所有 .md 改名加日期前缀"), confirm a plan card with todos + 批准/拒绝 appears, and 批准 runs the follow-up.

- [ ] **Step 6: Commit**

```bash
git add crates/agent-ui/frontend/app/chat.js crates/agent-ui/frontend/app/i18n.js crates/agent-ui/frontend/styles.css
git commit -m "feat(ui): 对话 plan card + todos + plan-mode toggle"
```

---

## Task 5: Make the model actually plan (system-prompt nudge)

**Files:**
- Modify: `crates/agent-runtime/src/prompt.rs`

**Context:** Plan Mode only helps if the model uses `todo_write` + `exit_plan_mode` when planning is on. The default prompt assembler builds the system prompt; add a fragment that, in plan mode, instructs the model to first lay out todos and submit via `exit_plan_mode` before any side-effecting action.

- [ ] **Step 1: Find where the system prompt is assembled**

Read `crates/agent-runtime/src/prompt.rs` (`PromptAssembler::defaults().assemble()`). Identify how fragments are added.

- [ ] **Step 2: Add a plan-mode fragment + setter**

Add a method on `AgentSession` to append a plan-mode instruction to `system_prompt` when planning is enabled (call it from `set_planning_mode(true)`):

```rust
    pub fn set_planning_mode(&mut self, on: bool) {
        self.planning_only = on;
        if on && !self.system_prompt.contains("PLAN_MODE") {
            self.system_prompt.push_str(
                "\n\n[PLAN_MODE] 现在处于计划模式:先用 todo_write 列出步骤,再用 exit_plan_mode 提交\
                 计划等用户批准;批准前不要执行任何有副作用的操作(写文件、跑命令、外发)。只读查询可先做。",
            );
        }
    }
```

(Replace the Task-2 `set_planning_mode` stub with this version.)

- [ ] **Step 3: Build + a scripted test still passes**

Run: `cargo test -p agent-runtime --release`
Expected: PASS (the Task-2 plan test still holds; the prompt change is additive).

- [ ] **Step 4: Commit**

```bash
git add crates/agent-runtime/src/agent.rs
git commit -m "feat: plan-mode system-prompt nudge (todo_write then exit_plan_mode)"
```

---

## Task 6: Microcompact — bound oversized tool results (robustness borrow)

**Files:**
- Modify: `crates/agent-runtime/src/conversation.rs`
- Modify: `crates/agent-ui/src/main.rs`

**Context:** Two context overflows this project already hit (a large file read; a full-history baostock query) came from a *single* oversized tool result. Borrow Claude Code's microcompact idea: cap any tool result fed back to the model. Implement a generic truncation and apply it in the chat executor path so no single tool can blow the window.

- [ ] **Step 1: Write the failing test**

Add to `conversation.rs` tests:

```rust
    #[test]
    fn bounds_oversized_tool_result() {
        let big = serde_json::json!({"rows": "x".repeat(100_000)});
        let bounded = bound_tool_result(&big, 4_000);
        let text = serde_json::to_string(&bounded).unwrap();
        assert!(text.len() <= 4_200, "len was {}", text.len());
        assert!(text.contains("truncated"));
    }

    #[test]
    fn small_tool_result_passes_through() {
        let small = serde_json::json!({"ok": true});
        assert_eq!(bound_tool_result(&small, 4_000), small);
    }
```

- [ ] **Step 2: Run it to confirm it fails**

Run: `cargo test -p agent-runtime --release bound`
Expected: FAIL — `bound_tool_result` not found.

- [ ] **Step 3: Implement**

In `conversation.rs`:

```rust
use serde_json::{json, Value};

/// Cap a tool result so a single oversized payload can't overflow the context window
/// (Claude Code microcompact idea). If the serialized value exceeds `max_chars`, replace
/// it with a truncated-text marker keeping the head of the content.
pub fn bound_tool_result(value: &Value, max_chars: usize) -> Value {
    let text = value.to_string();
    if text.chars().count() <= max_chars {
        return value.clone();
    }
    let head: String = text.chars().take(max_chars).collect();
    json!({
        "truncated": true,
        "note": "工具结果过大,已截断;请缩小查询范围(如日期区间/数量上限)再试",
        "head": head,
    })
}
```

Export in `lib.rs`: add `bound_tool_result` to the `pub use conversation::{...}` list.

- [ ] **Step 4: Apply it in the chat executor path**

In `agent-ui/src/main.rs`, wrap MCP/web results. Simplest: a thin executor wrapper that bounds outputs. Add:

```rust
struct Bounded<E> { inner: E, max_chars: usize }
impl<E: ToolExecutor + Send + Sync> ToolExecutor for Bounded<E> {
    fn execute(&self, tool: &str, action: &str, parameters: &Value)
        -> impl std::future::Future<Output = Result<Value, String>> + Send {
        let fut = self.inner.execute(tool, action, parameters);
        let max = self.max_chars;
        async move { fut.await.map(|v| agent_runtime::bound_tool_result(&v, max)) }
    }
}
```

Wrap the web + MCP routes, e.g. `.route("web", Bounded { inner: SearchExecutor::new(web_search), max_chars: 24_000 })` and likewise each `McpExecutor`.

- [ ] **Step 5: Run tests + build**

Run: `cargo test -p agent-runtime --release bound` then `cargo build --release --manifest-path crates/agent-ui/Cargo.toml`
Expected: PASS + Finished.

- [ ] **Step 6: Commit**

```bash
git add crates/agent-runtime/src/conversation.rs crates/agent-runtime/src/lib.rs crates/agent-ui/src/main.rs
git commit -m "feat: microcompact — bound oversized tool results (borrowed from Claude Code)"
```

---

## Self-Review

**1. Spec coverage:**
- Plan proposed → human approves → executes: Tasks 2 (core), 3 (backend), 4 (UI). ✅
- TodoWrite: Task 1 (model) + Task 2 (`todo_write` control tool) + Task 4 (render). ✅
- Applies to 对话: Tasks 3–4. ✅ (工作流 canvas reuses the same `TodoItem`/`PlanProposed`/control tools — explicitly a separate follow-on plan.)
- "对话也要" + read-only steps still planned: Task 2 allows read-only tools in plan mode, so even read-only 对话 can propose+approve a plan. ✅
- Model actually plans: Task 5 prompt nudge. ✅
- Recurring overflow robustness: Task 6 microcompact. ✅

**2. Placeholder scan:** No TBD/"handle errors"/vague steps; each code step has concrete code. The few "match the real in-file helper name" notes (Task 2 `parse_tool_args`/`record`/`answer_tool`) are unavoidable because they depend on private helpers in `agent.rs` the implementer must read — they are flagged explicitly, not left implicit.

**3. Type consistency:** `TodoItem`/`TodoStatus`/`parse_todo_write_args` (Task 1) are used consistently in Tasks 2–4; `AgentOutcome::PlanProposed { plan, todos, state, audit }` matches between agent.rs (Task 2) and main.rs (Task 3); `register_plan_control_tools` defined in Task 2, called in Task 3; `chat` returns `Value` with `{kind}` consistently across Tasks 3–4; `bound_tool_result(&Value, usize)` consistent in Task 6.

**Follow-on (separate plan, not here):** 工作流 LiteGraph canvas that renders `PlanProposed`/todos as nodes with per-node L2/L3 approval; MCP/技能 config + management UI.

---

## Execution Handoff

Plan complete and saved to `docs/superpowers/plans/2026-06-26-plan-mode-and-todowrite.md`. Two execution options:

**1. Subagent-Driven (recommended)** — fresh subagent per task, two-stage review between tasks.
**2. Inline Execution** — execute tasks in this session with checkpoints.

Which approach?
