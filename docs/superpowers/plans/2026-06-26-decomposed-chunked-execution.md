# 对话分块执行 (Decomposed / Chunked Execution) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let 对话 handle a big multi-part task (e.g. an 8-section market report) by **decomposing it into ordered sub-tasks, running each in its own bounded sub-session, accumulating each part's text, then assembling the final answer** — so no single turn carries the whole task and the context never overflows.

**Architecture:** A model-driven decomposition (`decompose.rs`: model → ordered sub-task list; model → assembled report) plus a "深度任务" path in the chat command that runs each sub-task with a fresh `AgentSession` (the existing read-only data tools), seeded only with that sub-task + a bounded summary of prior parts, emitting per-step progress events. The frontend gets a 深度任务 toggle and renders the steps as a live checklist, then the streamed final report.

**Tech Stack:** Rust (agent-runtime, agent-ui/Tauri), Preact/htm (vendored), serde_json, the existing `AgentSession` loop + tools.

---

## File Structure

- **Create `crates/agent-runtime/src/decompose.rs`** — `decompose_task(model, task, max_steps) -> Result<Vec<SubTask>>` (the model returns an ordered JSON list of sub-tasks) and `assemble_report(model, task, parts) -> Result<String>` (the model stitches the part texts into the final answer). `SubTask { title, instruction }`. Unit-tested with `ScriptedModel`.
- **Modify `crates/agent-runtime/src/lib.rs`** — export `decompose::{decompose_task, assemble_report, SubTask}`.
- **Modify `crates/agent-ui/src/main.rs`** — `chat` gains a `deep` flag; when set, runs the decomposition flow: decompose → per-part bounded session → accumulate (capped) → assemble; emits `chat-step` events (index/title/status) for live progress; returns the assembled report.
- **Modify `crates/agent-ui/frontend/app/chat.js`** — 深度任务 toggle, a steps checklist that updates from `chat-step` events, final report rendered as usual.
- **Modify `crates/agent-ui/frontend/app/i18n.js` + `styles.css`** — strings + styles for the toggle and the steps checklist.

> The existing `autonomy` pack (`TaskPlan`/`SessionStepRunner`) is the heavier orchestration engine (dependency graphs, retries, checkpoints). v1 uses a simple **sequential** loop (the report sections are sequential/independent), which is less code and enough here; adopting the autonomy pack for dependency-graph cases is a documented follow-up.

---

## Task 1: Decomposition + assembly (`decompose.rs`)

**Files:**
- Create: `crates/agent-runtime/src/decompose.rs`
- Modify: `crates/agent-runtime/src/lib.rs`

**Context:** `Model` is the trait in `crate::model` with `async fn complete(&mut self, &[ChatMessage], &Value) -> Result<AssistantTurn>`. `ChatMessage::new(role, content)`. `ScriptedModel::new(vec![AssistantTurn{...}])` returns canned turns (see `model.rs` tests). An `AssistantTurn` has `content: Option<String>`. We ask the model for strict JSON and parse it; if parsing fails we return an error (caller falls back to a single-step = the whole task).

- [ ] **Step 1: Write the failing test**

Create `crates/agent-runtime/src/decompose.rs` with tests at the bottom:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AssistantTurn, ScriptedModel};

    fn turn(text: &str) -> AssistantTurn {
        AssistantTurn { content: Some(text.to_owned()), tool_calls: vec![] }
    }

    #[tokio::test]
    async fn decomposes_into_ordered_subtasks() {
        let json = r#"[{"title":"行业板块","instruction":"查并写行业板块结构"},
                       {"title":"资金流向","instruction":"查并写资金流向"}]"#;
        let mut model = ScriptedModel::new(vec![turn(json)]);
        let steps = decompose_task(&mut model, "盘后复盘", 8).await.unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].title, "行业板块");
        assert_eq!(steps[1].instruction, "查并写资金流向");
    }

    #[tokio::test]
    async fn decompose_errors_on_non_json() {
        let mut model = ScriptedModel::new(vec![turn("not json")]);
        assert!(decompose_task(&mut model, "x", 8).await.is_err());
    }

    #[tokio::test]
    async fn assemble_returns_model_text() {
        let mut model = ScriptedModel::new(vec![turn("# 报告\n…")]);
        let out = assemble_report(&mut model, "盘后复盘", &["A".into(), "B".into()]).await.unwrap();
        assert!(out.contains("报告"));
    }
}
```

- [ ] **Step 2: Run it to confirm it fails**

Run: `cargo test -p agent-runtime --release decompose::`
Expected: FAIL — module / functions not found.

- [ ] **Step 3: Implement**

Top of `crates/agent-runtime/src/decompose.rs`:

```rust
//! Model-driven task decomposition for chunked execution: split one big task into ordered
//! sub-tasks (each later run in its own bounded session), then assemble the parts. Keeping
//! each sub-task's context small is what prevents the whole-task-in-one-prompt overflow.

use anyhow::{anyhow, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::model::{ChatMessage, Model};

/// One unit of work: a short title (for UI) + the instruction handed to a sub-session.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct SubTask {
    pub title: String,
    pub instruction: String,
}

/// Ask the model to break `task` into at most `max_steps` ordered sub-tasks as strict JSON.
pub async fn decompose_task(
    model: &mut impl Model,
    task: &str,
    max_steps: usize,
) -> Result<Vec<SubTask>> {
    let system = format!(
        "把用户的大任务拆成有序、互相独立的子任务(最多 {max_steps} 个),每个子任务能在一个\
         独立步骤里完成。只输出 JSON 数组,元素为 {{\"title\":\"短标题\",\"instruction\":\"该步要做什么\"}},\
         不要任何额外文字。"
    );
    let messages = vec![
        ChatMessage::new("system", system),
        ChatMessage::new("user", task),
    ];
    let turn = model.complete(&messages, &json!([])).await?;
    let text = turn.content.unwrap_or_default();
    let json = extract_json_array(&text).ok_or_else(|| anyhow!("decomposition was not a JSON array"))?;
    let steps: Vec<SubTask> = serde_json::from_str(&json)?;
    if steps.is_empty() {
        return Err(anyhow!("decomposition produced no steps"));
    }
    Ok(steps.into_iter().take(max_steps).collect())
}

/// Ask the model to assemble the finished part texts into the final answer for `task`.
pub async fn assemble_report(model: &mut impl Model, task: &str, parts: &[String]) -> Result<String> {
    let joined = parts
        .iter()
        .enumerate()
        .map(|(i, p)| format!("## 部分 {}\n{}", i + 1, p))
        .collect::<Vec<_>>()
        .join("\n\n");
    let messages = vec![
        ChatMessage::new(
            "system",
            "把以下各部分整合成一份连贯、完整的最终报告,保留数据与结论,去掉重复,按用户原任务的结构组织。",
        ),
        ChatMessage::new("user", format!("原任务:{task}\n\n各部分内容:\n{joined}")),
    ];
    let turn = model.complete(&messages, &json!([])).await?;
    Ok(turn.content.unwrap_or_default())
}

/// Pull the first top-level JSON array out of a model reply (tolerates code fences / prose).
fn extract_json_array(text: &str) -> Option<String> {
    let start = text.find('[')?;
    let end = text.rfind(']')?;
    if end <= start {
        return None;
    }
    let candidate = &text[start..=end];
    serde_json::from_str::<Value>(candidate).ok()?;
    Some(candidate.to_owned())
}
```

In `crates/agent-runtime/src/lib.rs` core base section add `pub mod decompose;` and in the re-exports add `pub use decompose::{assemble_report, decompose_task, SubTask};`.

- [ ] **Step 4: Run tests to confirm pass**

Run: `cargo test -p agent-runtime --release decompose::`
Expected: PASS (3 tests).

- [ ] **Step 5: Commit**

```bash
git add crates/agent-runtime/src/decompose.rs crates/agent-runtime/src/lib.rs
git commit -m "feat: model-driven task decomposition + report assembly (decompose.rs)"
```

---

## Task 2: Chunked execution path in the chat command

**Files:**
- Modify: `crates/agent-ui/src/main.rs`

**Context:** The `chat` command builds a fresh `AgentSession` with read-only tools (clock/web/baostock/pg) and runs `start_with_history`. For deep mode we instead: (1) `decompose_task`, (2) for each sub-task build a **fresh** session (`build_deep_session` — same tools, no shared history) and run it seeded with the sub-task + a bounded summary of prior parts, capturing the response text, (3) `assemble_report`. Progress is emitted as `chat-step` events. The per-part output and the running summary are length-capped (reuse `cap_text` with `CHAT_MEMORY_MAX_CHARS`) so the accumulation stays small.

- [ ] **Step 1: Add the `deep` flag + dispatch**

Change the `chat` signature to add `deep: bool` (after `plan_mode`). At the top of `chat`, after the ready-gate, branch:

```rust
    if deep {
        return run_deep_task(&app, &state, &message).await;
    }
```

- [ ] **Step 2: Implement `run_deep_task` + a per-part session factory**

Add (near `chat`):

```rust
/// Build a fresh read-only chat session (same tools as `chat`) for one decomposition step.
fn build_deep_session(state: &AppState) -> HostSession {
    let model = LlamaProvider::new(&state.model_endpoint, &state.model_label, 0.3);
    let web_search = WebSearch::new(vec![Box::new(SearxngProvider::new(
        searxng_endpoint(),
        searxng_engines(),
    ))]);
    let mut registry = build_chat_registry();
    let mut executor = CompositeExecutor::new()
        .route("clock", ClockExecutor)
        .route("web", Bounded { inner: SearchExecutor::new(web_search), max_chars: 8_000 });
    // MCP tools are added by the caller in run_deep_task (needs the mcp lock); see below.
    let mut session = AgentSession::new(model, registry, executor);
    session.set_streaming(false);
    session
}
```

> Note: `build_deep_session` can't take the MCP lock itself (async). Implement the tool wiring inline in `run_deep_task` instead — duplicate the registry+executor build from `chat` (clock/web/mcp_admin + the connected MCP servers) into a small local closure or helper that returns `(ToolRegistry, CompositeExecutor)` given `&AppState` and the locked mcp; reuse it for both `chat` and each deep step. The implementer should factor the existing chat tool-wiring block into a reusable `async fn build_chat_tools(state) -> (ToolRegistry, CompositeExecutor)` and call it from `chat` and per step.

```rust
/// Decompose → run each sub-task in its own bounded session → assemble. Emits `chat-step`
/// progress events so the UI shows a live checklist; streams nothing per step (kept simple).
async fn run_deep_task(
    app: &AppHandle,
    state: &State<'_, AppState>,
    message: &str,
) -> Result<Value, String> {
    let mut planner = LlamaProvider::new(&state.model_endpoint, &state.model_label, 0.2);
    let steps = agent_runtime::decompose_task(&mut planner, message, 10)
        .await
        .map_err(|e| format!("分解失败:{e}"))?;
    // Announce the plan to the UI.
    let titles: Vec<String> = steps.iter().map(|s| s.title.clone()).collect();
    let _ = app.emit("chat-step", json!({"phase":"plan","titles":titles}));

    let mut parts: Vec<String> = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        let _ = app.emit("chat-step", json!({"phase":"run","index":index,"title":step.title}));
        let (registry, executor) = build_chat_tools(state).await;
        let mut session = AgentSession::new(
            LlamaProvider::new(&state.model_endpoint, &state.model_label, 0.3),
            registry,
            executor,
        );
        session.set_streaming(false);
        // Seed: this step's instruction + a bounded summary of finished parts (no full history).
        let prior = parts
            .iter()
            .enumerate()
            .map(|(i, p)| format!("[已完成 {}] {}", i + 1, cap_text(p, 1_200)))
            .collect::<Vec<_>>()
            .join("\n");
        let seeded = if prior.is_empty() {
            step.instruction.clone()
        } else {
            format!("{}\n\n[已完成部分摘要,供你衔接,勿重复]\n{}", step.instruction, prior)
        };
        let text = match session.start(&seeded).await.map_err(|e| e.to_string())? {
            AgentOutcome::Responded { response, .. } => response,
            AgentOutcome::Failed { reason, .. } => format!("(本步失败:{reason})"),
            _ => "(本步未产出)".to_owned(),
        };
        parts.push(cap_text(&text, CHAT_MEMORY_MAX_CHARS));
        let _ = app.emit("chat-step", json!({"phase":"done","index":index}));
    }

    let _ = app.emit("chat-step", json!({"phase":"assemble"}));
    let report = assemble_report(&mut planner, message, &parts)
        .await
        .map_err(|e| e.to_string())?;
    let report = cap_text(&report, CHAT_DISPLAY_MAX_CHARS);
    record_chat_exchange(state, message, &report).await;
    Ok(json!({"kind":"text","text":report}))
}
```

(Add `use agent_runtime::assemble_report;` or call it fully-qualified. `build_chat_tools` is the factored helper noted above.)

- [ ] **Step 3: Build**

Run: `cargo build --release --manifest-path crates/agent-ui/Cargo.toml`
Expected: Finished, no errors. (The `chat` command's existing inline tool-wiring is now `build_chat_tools`; verify `chat` still compiles and behaves the same in non-deep mode.)

- [ ] **Step 4: Commit**

```bash
git add crates/agent-ui/src/main.rs
git commit -m "feat(ui): deep-task chat path — decompose, run per-part, assemble"
```

---

## Task 3: Frontend — 深度任务 toggle + steps checklist

**Files:**
- Modify: `crates/agent-ui/frontend/app/chat.js`
- Modify: `crates/agent-ui/frontend/app/i18n.js`
- Modify: `crates/agent-ui/frontend/styles.css`

**Context:** `chat` now takes `deep`. The backend emits `chat-step` events: `{phase:"plan",titles}`, `{phase:"run",index,title}`, `{phase:"done",index}`, `{phase:"assemble"}`. Show a checklist that fills in as steps complete; the final `{kind:text}` reply renders as the report. Text only via interpolation.

- [ ] **Step 1: i18n**

In `i18n.js` add to both maps:
```js
    // zh
    deep_mode: "深度任务", deep_planning: "正在分解任务…", deep_assembling: "正在汇总报告…",
```
```js
    // en
    deep_mode: "Deep task", deep_planning: "Decomposing…", deep_assembling: "Assembling…",
```

- [ ] **Step 2: Toggle + step state + listener**

In `chat.js` add `const [deepMode, setDeepMode] = useState(false);` and a steps state `const [steps, setSteps] = useState(null);` (null = none). Add a `chat-step` listener in a `useEffect` (like the `chat-token` one):

```js
  useEffect(() => {
    let un;
    listen("chat-step", (e) => {
      const p = e.payload || {};
      if (p.phase === "plan") setSteps((p.titles || []).map((t) => ({ title: t, status: "pending" })));
      else if (p.phase === "run") setSteps((s) => (s || []).map((it, i) => (i === p.index ? { ...it, status: "running" } : it)));
      else if (p.phase === "done") setSteps((s) => (s || []).map((it, i) => (i === p.index ? { ...it, status: "completed" } : it)));
    }).then((fn) => (un = fn));
    return () => un && un();
  }, []);
```

Pass `deep: deepMode` in the `send()` invoke: `await invoke("chat", { message, planMode, deep: deepMode })`. Clear steps at the start of `send()` (`setSteps(null)`).

- [ ] **Step 3: Render the toggle + checklist**

Add next to the plan toggle in `.chat-top`:
```js
        <label class="plan-toggle">
          <input type="checkbox" checked=${deepMode} onChange=${(e) => setDeepMode(e.target.checked)} />
          ${t("deep_mode")}
        </label>
```
Above the composer (or in the log), render the live checklist while busy:
```js
      ${steps
        ? html`<ul class="deep-steps">
            ${steps.map((s, i) => html`<li class=${"deep-step " + s.status} key=${i}>
              <span class="dot"></span>${s.title}
            </li>`)}
          </ul>`
        : ""}
```

- [ ] **Step 4: Styles**

Append to `styles.css`:
```css
.deep-steps { list-style: none; margin: 6px 0; padding: 8px 12px; background: var(--panel); border: 1px solid var(--border); border-radius: 10px; }
.deep-step { display: flex; align-items: center; gap: 8px; padding: 3px 0; color: var(--muted); }
.deep-step .dot { width: 8px; height: 8px; border-radius: 50%; background: var(--muted); }
.deep-step.running .dot { background: var(--warn); }
.deep-step.running { color: var(--text); }
.deep-step.completed .dot { background: var(--ok); }
.deep-step.completed { color: var(--text); }
```

- [ ] **Step 5: Syntax check + manual verify**

Run: `node --check crates/agent-ui/frontend/app/chat.js`
Expected: no output.
Rebuild + relaunch; turn on 深度任务; send a multi-section request; confirm the checklist fills step by step and a final assembled report appears without an overflow.

- [ ] **Step 6: Commit**

```bash
git add crates/agent-ui/frontend/app/chat.js crates/agent-ui/frontend/app/i18n.js crates/agent-ui/frontend/styles.css
git commit -m "feat(ui): 深度任务 toggle + live steps checklist"
```

---

## Self-Review

**1. Spec coverage:** Decompose into parts (Task 1 `decompose_task`); run each part in its own bounded session (Task 2 per-part fresh `AgentSession`, no shared history, only a capped prior-summary seed); accumulate capped part texts (Task 2 `parts` + `cap_text`); assemble final report (Task 1 `assemble_report`, Task 2 call); live progress (Task 2 `chat-step` events, Task 3 checklist); user trigger (Task 3 深度任务 toggle → Task 2 `deep` flag). The original failure (whole task in one 70k prompt) is structurally avoided — no step ever holds the whole task. ✅

**2. Placeholder scan:** Concrete code in every code step. The one factoring note (extract `build_chat_tools` from the existing `chat` tool-wiring) is explicit, not vague — the implementer factors the existing block and calls it from `chat` + each deep step.

**3. Type consistency:** `SubTask{title,instruction}` (Task 1) used in Task 2; `decompose_task(&mut model, task, max)` / `assemble_report(&mut model, task, &[String])` signatures consistent between Task 1 and Task 2; `chat-step` event shapes consistent between Task 2 (emit) and Task 3 (consume); `cap_text` / `CHAT_MEMORY_MAX_CHARS` / `CHAT_DISPLAY_MAX_CHARS` already exist in main.rs.

**Follow-ups (separate):** adopt the `autonomy` pack for dependency-graph / retry / checkpointed plans; stream each part live (v1 streams nothing per part); the 工作流 canvas as the visual editor of the same decomposition; saving the assembled report to a `.md` file as a gated node.

---

## Execution Handoff

Plan saved to `docs/superpowers/plans/2026-06-26-decomposed-chunked-execution.md`. Two execution options:

**1. Subagent-Driven (recommended)** — fresh subagent per task, two-stage review.
**2. Inline Execution** — execute in this session with checkpoints.

Which approach?
