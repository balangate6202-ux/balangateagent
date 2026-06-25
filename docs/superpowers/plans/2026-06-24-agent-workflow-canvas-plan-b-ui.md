# Agent Workflow Canvas — Plan B: Tauri UI

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 给 Plan A 的工作流内核长出可视化的脸:应用壳(左侧图标导航 + i18n)、对话视图、LiteGraph 工作流画布(节点从事件流实时点亮、risk 配色)、**统一审批卡**(节点 L2/L3 与云端 EgressCard 同一组件)、模型/API 选择;协作/技能/MCP 为导航占位。

**Architecture:** 复用现有 Tauri 单进程 + `server-event` 事件流(Plan A、token 流式都已就绪)。**graph-as-trace**:agent 跑出的工具调用 = 画布节点,现有 `tool_status`/`approval_request`/`token`/`result` 事件直接驱动节点状态——画布是事件流的"图形渲染",不是新执行引擎。新增的可测后端很小(构件调色板数据);画布/壳是前端,**靠启动验证**(headless 无法自动 e2e)。

**Tech Stack:** Rust(Tauri 命令薄封装)+ 前端 vendored **LiteGraph.js**(画布)+ **Preact/htm**(壳/对话/审批/参数,均本地文件、零构建、离线)+ 现有 `agent-runtime`(component_views / gate / 事件)。

**安全红线(继承,不可破):** UI 无执行权;节点 risk 由内核算(Plan A `node_risk`/`gate_node`),前端只显示不声明;模型/工具文本一律 `textContent`/默认转义,**绝不 innerHTML**;审批必须人点确认才执行;graph-as-trace 不按边传数据。

---

## 决策(实现前已定,继承自 spec/Plan A)

- **视图合一**:工作流视图 = 对话停靠区 + 画布(对话驱动)。轻量「对话」入口独立保留。
- **⭐ 审批/调用 id 契约(前后端契约,先于 Task 1/2 定;安全相关)**:每次工具调用有唯一 `call_id`(= `WireToolCall.id`)。
  - `tool_status` 事件带 `call_id`;`approval_request` 事件带 `approval_id`(= 待审批调用的 `call_id`)。
  - `approve`/`deny`(命令与 `ClientRequest`)**必须携带 `approval_id`**;后端在执行前校验它等于当前待审批调用的 id,**不等则拒绝、不执行**(防批错动作 / 陈旧重复审批)。Fail-closed。
- **画布数据来源(graph-as-trace)**:节点/状态由 `server-event` 流驱动。**节点 key = `call_id`(每次调用唯一),不是 `tool.action`**——否则重复调用(如 read_file 调 3 次)会被错并成一个节点,trace 不忠实。`approval_request` → 对应 call_id 节点进 AwaitingApproval + 弹审批卡;`token`→流式;`result`→终态。
- **统一审批卡**:`approval_request`(工具 L2/L3)与云端 `EgressCard` 渲染为同一组件,字段对齐(title/risk/reasons/parameters + `approval_id`)。**egress 卡的 risk 也标 L3**(外发=L3),与工具卡风险呈现一致。
- **构件调色板**:后端 `list_components` 暴露每个构件的 id/kind/risk/applicability/端口。

---

## File Structure

**后端(可测,在 agent-runtime):**
- Modify `crates/agent-runtime/src/component.rs` — `ComponentView`(可序列化的构件展示视图)+ `component_views(&ComponentRegistry) -> Vec<ComponentView>`。
- Modify `crates/agent-runtime/src/agent.rs` — `DispatchRecord` 加 `call_id`(serde default);`pending_approval_id()` getter。
- Modify `crates/agent-runtime/src/ipc.rs` — `ServerEvent::ToolStatus` 加 `call_id`、`ApprovalRequest` 加 `approval_id`;`ClientRequest::Approve`/`Deny` 加 `approval_id`。
- Modify `crates/agent-runtime/src/ipc_server.rs` — emit 带 id;approve/deny 前校验 `approval_id`,不匹配拒绝(可测)。

**Tauri 薄封装(启动验证):**
- Modify `crates/agent-ui/src/main.rs` — `list_components` / `list_providers` 命令;注册到 `invoke_handler`。

**前端(启动验证,均 vendored 本地文件、零构建):**
- Create `crates/agent-ui/frontend/vendor/litegraph.js` `litegraph.css`(从 litegraph.js 发行版拷入,不走 CDN)。
- Create `crates/agent-ui/frontend/vendor/preact.module.js` `htm.module.js`(本地拷入)。
- Rewrite `crates/agent-ui/frontend/index.html` — 应用壳骨架(左导航 + 内容容器)。
- Create `crates/agent-ui/frontend/app/shell.js` — 导航 + 视图路由(Preact/htm)。
- Create `crates/agent-ui/frontend/app/i18n.js` — 中/英文案表 + 切换。
- Create `crates/agent-ui/frontend/app/chat.js` — 对话视图(移植现有 IM 气泡 + 流式)。
- Create `crates/agent-ui/frontend/app/canvas.js` — LiteGraph 画布 + 事件→节点映射 + risk 配色。
- Create `crates/agent-ui/frontend/app/approval.js` — 统一审批卡组件。
- Create `crates/agent-ui/frontend/app/settings.js` — 模型/API 选择。
- Modify `crates/agent-ui/frontend/styles.css` — 壳/导航/画布容器样式。
- Modify `crates/agent-ui/tauri.conf.json` — 若需放宽 CSP 以加载本地 vendor(保持 `connect-src` 仅本机模型端点)。

---

## Part 1 — 后端构件调色板(TDD)

### Task 1: `ComponentView` + `component_views`

**Files:**
- Modify: `crates/agent-runtime/src/component.rs`
- Modify: `crates/agent-runtime/src/lib.rs`(re-export)

- [ ] **Step 1: 写失败测试**(`component.rs` 的 `#[cfg(test)] mod tests` 内追加)

```rust
#[test]
fn component_views_expose_kernel_risk_and_self_description() {
    let mut registry = ComponentRegistry::new();
    registry.register(Component::bind(
        "send_email",
        ComponentKind::Tool,
        ComponentSpec {
            applicability: "给某人发邮件".into(),
            keywords: vec!["email".into()],
            input_ports: vec![Port { name: "to".into(), ty: "text".into() }],
            output_ports: vec![],
        },
        Some(ConnectorCapability { declared_read_only: false, has_external_side_effect: true }),
    ));
    let views = component_views(&registry);
    let view = views.iter().find(|v| v.id == "send_email").expect("present");
    assert_eq!(view.risk, RiskLevel::L3);           // 内核算,非自描述
    assert_eq!(view.applicability, "给某人发邮件");  // 描述层
    assert_eq!(view.input_ports.len(), 1);
    // 可序列化(供 Tauri 传给前端)
    let json = serde_json::to_string(view).unwrap();
    assert!(json.contains("send_email"));
}
```

- [ ] **Step 2: 运行,确认失败**

Run: `cargo test -p agent-runtime --lib component_views_expose`
Expected: 编译失败(`ComponentView`/`component_views` 不存在)。

- [ ] **Step 3: 实现**(`component.rs`,`ComponentRegistry` impl 之后)

```rust
/// 构件的前端展示视图:把描述层 + 内核算出的 risk 合成一个可序列化对象给画布调色板。
/// risk 由 `Component::risk()` 计算(内核),不是自描述字段。
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ComponentView {
    pub id: String,
    pub kind: ComponentKind,
    pub risk: RiskLevel,
    pub applicability: String,
    pub keywords: Vec<String>,
    pub input_ports: Vec<Port>,
    pub output_ports: Vec<Port>,
}

/// 把注册表里的全部构件转成可发给前端的视图列表。
pub fn component_views(registry: &ComponentRegistry) -> Vec<ComponentView> {
    let mut views: Vec<ComponentView> = registry
        .components
        .values()
        .map(|component| ComponentView {
            id: component.id.clone(),
            kind: component.kind,
            risk: component.risk(),
            applicability: component.spec.applicability.clone(),
            keywords: component.spec.keywords.clone(),
            input_ports: component.spec.input_ports.clone(),
            output_ports: component.spec.output_ports.clone(),
        })
        .collect();
    views.sort_by(|a, b| a.id.cmp(&b.id)); // 稳定顺序,前端列表不抖
    views
}
```

注意:`component_views` 读取 `registry.components`(同模块内私有字段可见);`RiskLevel` 已 `Serialize`(Plan A 确认)。`ComponentView` 只 `Serialize`(发往前端),无需 `Deserialize`。

- [ ] **Step 4: re-export**(`crates/agent-runtime/src/lib.rs`,扩充 component re-export)

```rust
pub use component::{
    Component, ComponentKind, ComponentRegistry, ComponentSpec, ComponentView, Port,
    component_views,
};
```

- [ ] **Step 5: 运行测试**

Run: `cargo test -p agent-runtime --lib component`
Expected: PASS（含新测试）。

- [ ] **Step 6: 全量回归 + fmt + 提交**

Run: `cargo test --all-features && cargo fmt --check`
Expected: 全绿、clean。
```bash
git add crates/agent-runtime/src/component.rs crates/agent-runtime/src/lib.rs
git commit -m "feat: ComponentView + component_views for the canvas palette"
```

### Task 1b: 审批/调用 id 契约(TDD,安全相关 — 先于前端做)

把 `call_id` 贯穿事件流,并让 approve/deny 校验 `approval_id`。这是前后端契约,必须在前端任何 Task 前定死。

**Files:**
- Modify: `crates/agent-runtime/src/agent.rs`(`DispatchRecord` 加 `call_id`;填充;`pending_approval_id()`)
- Modify: `crates/agent-runtime/src/ipc.rs`(事件/请求加 id 字段)
- Modify: `crates/agent-runtime/src/ipc_server.rs`(emit 带 id;approve/deny 校验)
- Modify: `crates/agent-runtime/tests/ipc_server.rs`(更新构造 + 加 mismatch 测试)

- [ ] **Step 1: 写失败测试**(`tests/ipc_server.rs` 追加;复用其 registry/OkExecutor)

```rust
#[tokio::test]
async fn approve_with_a_mismatched_id_is_rejected_and_nothing_executes() {
    let (client, server) = tokio::io::duplex(8192);
    let (server_reader, server_writer) = tokio::io::split(server);
    let (mut client_reader, mut client_writer) = tokio::io::split(client);
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "send_email", r#"{"to":"ops"}"#),
        AssistantTurn::message("done"),
    ]);
    let session = AgentSession::new(model, registry(), OkExecutor);
    let handle = tokio::spawn(serve(server_reader, server_writer, session));
    client_writer.write_all(&encode(&ClientRequest::StartTask { task: "email".into() }).unwrap()).await.unwrap();
    let first = collect_until_terminal_or_approval(&mut client_reader).await;
    let approval_id = first.iter().find_map(|e| match e {
        ServerEvent::ApprovalRequest { approval_id, .. } => Some(approval_id.clone()),
        _ => None,
    }).expect("approval id present");
    assert_eq!(approval_id, "c1"); // = call id

    // 用错误 id 审批 → 必须被拒、不执行。
    client_writer.write_all(&encode(&ClientRequest::Approve { approval_id: "WRONG".into() }).unwrap()).await.unwrap();
    let evs = collect_until_terminal(&mut client_reader).await;
    assert!(evs.iter().any(|e| matches!(e, ServerEvent::Error { message } if message.contains("approval"))));
    assert!(!evs.iter().any(|e| matches!(e, ServerEvent::ToolStatus { decision, .. } if decision=="executed_after_approval")));
    handle.await.unwrap().unwrap();
}
```
（需要一个 `collect_until_terminal_or_approval` 辅助:收到 `ApprovalRequest` 或终态即返回。仿现有 `collect_until_terminal` 加一个 `ApprovalRequest` 分支。)

- [ ] **Step 2: 运行,确认失败**:`cargo test -p agent-runtime --test ipc_server approve_with_a_mismatched_id` → 编译失败(`ApprovalRequest.approval_id`/`Approve.approval_id` 不存在)。

- [ ] **Step 3: 改类型 + 校验**
  - `agent.rs`:`DispatchRecord` 加 `pub call_id: String`,加 `#[serde(default)]`(兼容旧检查点);在 `record_dispatch`/`record_and_answer`/各 denial 分支用 `call.id` 填充。加 `pub fn pending_approval_id(&self) -> Option<String>`(`AwaitingApproval` 时返回 `self.pending.front().map(|c| c.id.clone())`)。
  - `ipc.rs`:`ServerEvent::ToolStatus { call_id, tool, action, decision, detail }`;`ServerEvent::ApprovalRequest { approval_id, card }`;`ClientRequest::Approve { approval_id }`;`ClientRequest::Deny { approval_id, reason }`。
  - `ipc_server.rs`:emit `tool_status` 带 `record.call_id`、`approval_request` 带 `session.pending_approval_id()`;处理 `Approve{approval_id}`/`Deny{approval_id,..}` 时先校验 `session.pending_approval_id().as_deref() == Some(&approval_id)`,不匹配 → `write_event(Error{"stale or mismatched approval id"})`、**不调** `approve()/deny()`。
  - 更新 `tests/ipc_server.rs` 里既有的 `ClientRequest::Approve`/`Deny` 构造,带上正确 `approval_id`(从 `ApprovalRequest` 取)。

- [ ] **Step 4: 运行**:`cargo test -p agent-runtime --test ipc_server` 全绿(新 mismatch 测试 + 既有 approval round-trip 用正确 id)。

- [ ] **Step 5: 全量回归 + fmt + 提交**
```bash
cargo test --all-features && cargo fmt --check
git add crates/agent-runtime/src/agent.rs crates/agent-runtime/src/ipc.rs crates/agent-runtime/src/ipc_server.rs crates/agent-runtime/tests/ipc_server.rs
git commit -m "feat: approval/call id contract — events carry call_id, approve verifies approval_id"
```

> agent-ui 的 `approve`/`deny` 命令(Task 2/原有)随后同样改为收 `approval_id` 并做同一校验(启动验证),与此处一致。

### Task 2: Tauri 命令 `list_components` / `list_providers`(薄封装,启动验证)

**Files:**
- Modify: `crates/agent-ui/src/main.rs`

构件注册表从 host 的工具注册表派生。`build_registry` 已构造 `ToolRegistry`(main.rs 内)。新增:在 `AppState` 里缓存一份 `ComponentRegistry`,并加两个只读命令。

- [ ] **Step 1: AppState 缓存构件注册表**

在 `build_session` 旁加一个 `build_component_registry(config) -> ComponentRegistry`(复用 `build_registry` 的 `ToolRegistry`),并在 `AppState` 加字段 `components: ComponentRegistry`、`main()` 里初始化。导入 `agent_runtime::{ComponentRegistry, ComponentView, component_views, ProviderConfig}`。

```rust
fn build_component_registry(config: &Config) -> agent_runtime::ComponentRegistry {
    let root = config.workspace.root.clone();
    agent_runtime::ComponentRegistry::from_tools(&build_registry(&root))
}
```

- [ ] **Step 2: 两个只读命令**

```rust
#[tauri::command]
fn list_components(state: State<'_, AppState>) -> Vec<agent_runtime::ComponentView> {
    agent_runtime::component_views(&state.components)
}

#[tauri::command]
fn list_providers(state: State<'_, AppState>) -> Vec<serde_json::Value> {
    state
        .config
        .model
        .providers
        .iter()
        .map(|p| serde_json::json!({
            "id": p.id,
            "kind": format!("{:?}", p.kind),   // Local / Cloud
            "model": p.model,
            "is_default": p.id == state.config.model.default,
        }))
        .collect()
}
```

- [ ] **Step 2b: approve/deny 命令带 `approval_id` + 校验(契约一致)**

把现有 `approve`/`deny` 命令签名改为收 `approval_id`,执行前校验等于 `session.pending_approval_id()`,不匹配则返回 `Err`、不执行(与 Task 1b 的 ipc_server 校验同语义)。

```rust
#[tauri::command]
async fn approve(app: AppHandle, state: State<'_, AppState>, approval_id: String) -> Result<(), String> {
    let mut guard = state.session.lock().await;
    let session = guard.as_mut().ok_or("no active session")?;
    if session.pending_approval_id().as_deref() != Some(&approval_id) {
        return Err("stale or mismatched approval id".into());
    }
    let forwarder = begin_stream(&app, session);
    let outcome = session.approve().await;
    end_stream(session, forwarder).await;
    let outcome = outcome.map_err(|e| e.to_string())?;
    emit_outcome(&app, &state, &outcome).await;
    Ok(())
}
// deny 同理:多收 approval_id,先校验再 session.deny(&reason)。
```

发往前端的 `approval_request` 事件也要带 `approval_id`(emit_outcome 在 `AwaitingApproval` 分支用 `session.pending_approval_id()` 填)。

- [ ] **Step 3: 注册命令**

`invoke_handler(tauri::generate_handler![start_task, approve, deny, cancel, list_components, list_providers])`。

- [ ] **Step 4: 编译 + 启动验证**

Run: `cargo build --release --manifest-path crates/agent-ui/Cargo.toml`
Expected: 编译通过。启动后(下文前端就绪后)在 devtools/console `await window.__TAURI__.core.invoke('list_components')` 返回构件数组,每项含 `id/kind/risk/applicability`。

- [ ] **Step 5: 提交**

```bash
git add crates/agent-ui/src/main.rs
git commit -m "feat(ui): list_components / list_providers commands"
```

---

## Part 2 — 前端(vendored、零构建、启动验证)

> 这一部分 headless 无法自动 e2e。每个任务的"验证"= release 构建启动 app(模型在 :1234)+ 在窗口/devtools 里按步骤肉眼确认。安全不变量(textContent/转义、risk 由后端给)在代码里硬保证并在 review 时检查。

### Task 3: vendor 第三方库(本地、不走 CDN)

**Files:**
- Create: `crates/agent-ui/frontend/vendor/{litegraph.js,litegraph.css,preact.module.js,hooks.module.js,htm.module.js}`

- [ ] **Step 1: 取得库文件并放入 vendor/**

LiteGraph:从 `litegraph.js` 发行版取 `build/litegraph.js` 与 `css/litegraph.css`。Preact:取 `preact.module.js`、`hooks.module.js`(preact/hooks)、`htm.module.js`(htm 的 preact 集成可用 `htm/preact` 或 `htm.module.js` + 手动 bind)。全部存为本地文件,**不引用任何 CDN**。

（若环境无法下载,实现者应向控制者报告 NEEDS_CONTEXT 请求离线提供这些文件——不要从 CDN 在运行时加载。）

- [ ] **Step 2: 验证无外链**

Run: `grep -rIn "https://\|http://\|cdn\|unpkg\|jsdelivr" crates/agent-ui/frontend/ | grep -v "127.0.0.1\|localhost"`
Expected: 无输出(除本机模型端点外无任何外链)。

- [ ] **Step 3: 提交**

```bash
git add crates/agent-ui/frontend/vendor
git commit -m "chore(ui): vendor LiteGraph + Preact/htm locally (no CDN)"
```

### Task 4: 应用壳 + 左侧图标导航 + i18n

**Files:**
- Rewrite: `crates/agent-ui/frontend/index.html`
- Create: `crates/agent-ui/frontend/app/i18n.js`, `crates/agent-ui/frontend/app/shell.js`
- Modify: `crates/agent-ui/frontend/styles.css`

- [ ] **Step 1: index.html 壳骨架**

```html
<!doctype html>
<html lang="zh-CN">
  <head>
    <meta charset="UTF-8" />
    <meta name="viewport" content="width=device-width, initial-scale=1.0" />
    <title>桌面智能体</title>
    <link rel="stylesheet" href="vendor/litegraph.css" />
    <link rel="stylesheet" href="styles.css" />
  </head>
  <body>
    <div id="app"></div>
    <script type="module" src="app/shell.js"></script>
  </body>
</html>
```

- [ ] **Step 2: i18n.js(中/英文案 + 切换)**

```js
const STRINGS = {
  zh: { chat: "对话", workflow: "工作流", collab: "协作", skills: "技能", mcp: "MCP",
        settings: "设置", run: "运行任务", approve: "批准", deny: "拒绝",
        no_approval: "暂无待审批", placeholder: "描述一个交给智能体的任务…",
        ready: "内核就绪 · 模型受控", running: "运行中…" },
  en: { chat: "Chat", workflow: "Workflow", collab: "Collab", skills: "Skills", mcp: "MCP",
        settings: "Settings", run: "Run task", approve: "Approve", deny: "Deny",
        no_approval: "No pending approval", placeholder: "Describe a task for the agent…",
        ready: "Kernel ready · model gated", running: "Running…" },
};
let lang = "zh";
export function t(key) { return (STRINGS[lang] && STRINGS[lang][key]) || key; }
export function setLang(next) { lang = next; }
export function getLang() { return lang; }
```

- [ ] **Step 3: shell.js(导航 + 视图路由,Preact/htm)**

左侧窄图标栏(💬对话 / 🔧工作流 / 👥协作 / 🧩技能 / 🔌MCP / ⚙️设置)+ 右侧内容区。点击切换 `view` 状态;右上角中/英切换调用 `setLang` 并重渲染。各视图模块动态渲染:`chat`→`renderChat`、`workflow`→`renderCanvas`、`settings`→`renderSettings`,其余占位("即将推出 / coming soon")。所有文本经 `t()`;**任何模型/工具字符串只用 textContent 或 Preact 文本插值(默认转义),绝不 innerHTML**。

```js
import { render } from "../vendor/preact.module.js";
import { useState } from "../vendor/hooks.module.js";
import htm from "../vendor/htm.module.js";
import { t, setLang, getLang } from "./i18n.js";
import { ChatView } from "./chat.js";
import { CanvasView } from "./canvas.js";
import { SettingsView } from "./settings.js";
const html = htm.bind((await import("../vendor/preact.module.js")).h);

const NAV = [["chat","💬"],["workflow","🔧"],["collab","👥"],["skills","🧩"],["mcp","🔌"],["settings","⚙️"]];

function App() {
  const [view, setView] = useState("workflow");
  const [, force] = useState(0);
  const body = view === "chat" ? html`<${ChatView}/>`
    : view === "workflow" ? html`<${CanvasView}/>`
    : view === "settings" ? html`<${SettingsView}/>`
    : html`<div class="placeholder-view">${t(view)} · 即将推出</div>`;
  return html`
    <div class="shell">
      <nav class="rail">
        ${NAV.map(([id, icon]) => html`
          <button class=${"rail-btn" + (view===id?" active":"")} title=${t(id)}
                  onClick=${() => setView(id)}>${icon}</button>`)}
        <button class="rail-btn lang" title="中/EN"
                onClick=${() => { setLang(getLang()==="zh"?"en":"zh"); force(n=>n+1); }}>文/A</button>
      </nav>
      <main class="content">${body}</main>
    </div>`;
}
render(html`<${App}/>`, document.getElementById("app"));
```

- [ ] **Step 4: styles.css 壳样式**

加 `.shell{display:flex;height:100vh}` `.rail{width:56px;...}` `.rail-btn{...}` `.rail-btn.active{...}` `.content{flex:1;overflow:auto}` `.placeholder-view{...}`(沿用现有深色配色)。

- [ ] **Step 5: 启动验证**

构建并启动(见 Task 2)。验证:左侧六个图标可切换视图;默认中文;点"文/A"切英文且导航文案变化;协作/技能/MCP 显示占位。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-ui/frontend/index.html crates/agent-ui/frontend/app/i18n.js crates/agent-ui/frontend/app/shell.js crates/agent-ui/frontend/styles.css
git commit -m "feat(ui): app shell with icon nav + i18n (Preact/htm)"
```

### Task 5: 对话视图(移植现有 IM 气泡 + 流式)

**Files:**
- Create: `crates/agent-ui/frontend/app/chat.js`

把现有 `frontend/app.js` 的逻辑(IM 气泡、`token` 流式累积成"回答"气泡、`tool_status`/`result`/`error`、`start_task`/`approve`/`deny`)迁成一个 `ChatView` Preact 组件。**保持 textContent/文本插值,绝不 innerHTML。** 审批卡复用 Task 6 的 `ApprovalCard`。`listen("server-event", ...)` 在组件挂载时订阅、卸载时取消。

- [ ] **Step 1: 实现 `ChatView`**(渲染消息列表 + 输入框 + 发送;事件处理同现有 app.js 语义,文案走 `t()`)。关键:流式 token 累积到当前"回答"气泡;`approval_request` 时渲染 `<${ApprovalCard} card=.../>`。
- [ ] **Step 2: 启动验证**:切到"对话",输入"列出工作区文件"→运行→中栏实时流出回答;审批类任务弹卡片,批准后执行。
- [ ] **Step 3: 提交** `git commit -m "feat(ui): chat view (IM bubbles + streaming) as a component"`

### Task 6: 统一审批卡组件

**Files:**
- Create: `crates/agent-ui/frontend/app/approval.js`

一个组件渲染**两类**待确认动作,字段对齐:工具 `approval_request`(tool/action/risk/reasons/parameters)与云端 `EgressCard`(provider/model/data categories)。点"批准"→`invoke('approve')`;"拒绝"→`invoke('deny',{reason})`。

```js
import htm from "../vendor/htm.module.js";
import { h } from "../vendor/preact.module.js";
import { t } from "./i18n.js";
const html = htm.bind(h);
const { invoke } = window.__TAURI__.core;

// card: { approval_id, tool, action, risk, reasons, parameters }
//   或 egress: { approval_id, provider, model, categories }
export function ApprovalCard({ card }) {
  if (!card) return html`<div class="approval empty">${t("no_approval")}</div>`;
  const title = card.tool ? `${card.tool}.${card.action}` : `${card.provider} · ${card.model}`;
  const lines = card.reasons || card.categories || [];
  const risk = card.risk ?? "L3";            // egress 外发统一标 L3,风险呈现一致
  const id = card.approval_id;
  return html`
    <div class="approval">
      <div class="approval-head"><b>${title}</b> · <span class="risk">${risk}</span></div>
      ${lines.map((r) => html`<div class="approval-reason">${r}</div>`)}
      <pre class="approval-params">${JSON.stringify(card.parameters ?? {}, null, 2)}</pre>
      <div class="approval-actions">
        <button onClick=${() => invoke("approve", { approvalId: id })}>${t("approve")}</button>
        <button onClick=${() => invoke("deny", { approvalId: id, reason: "rejected by user" })}>${t("deny")}</button>
      </div>
    </div>`;
}
```

> `approvalId`(camelCase)经 Tauri v2 自动映射到 Rust `approval_id`。`card.approval_id` 来自 `approval_request` 事件的 `approval_id`(= 待审批调用的 `call_id`)。egress 卡也带 `approval_id` 并标 L3。

- [ ] **Step 1: 实现 `ApprovalCard`**(上述代码;`JSON.stringify` 进 `<pre>` 的 textContent,安全)。
- [ ] **Step 2: 启动验证**:对话里触发一个 L2/L3 工具 → 卡片出现 → 批准后执行、拒绝则反馈。
- [ ] **Step 3: 提交** `git commit -m "feat(ui): unified approval card (tool L2/L3 + egress)"`

### Task 7: 工作流画布(LiteGraph + 事件→节点)

**Files:**
- Create: `crates/agent-ui/frontend/app/canvas.js`

`CanvasView` = 对话停靠区(复用输入 + `start_task`)+ LiteGraph 画布。**graph-as-trace**:订阅 `server-event`,把事件映射成节点:
- **节点 key = `call_id`(每次调用唯一)**——重复调用(read_file 调 3 次)= 3 个独立节点,trace 忠实;不可用 `tool.action` 合并;若该 call_id 节点不存在则按出现顺序新建、横向排布;
- `decision` → 节点灯:`executed*`=完成(绿)/`needs_approval`=待审批(琥珀,同时把对应 card 交给 `ApprovalCard`)/`denied`=跳过(灰)/失败=红;
- 节点标题 = `tool.action`(显示用);节点颜色按 risk(`list_components` 预取的 `{id:risk}` 表,事件无 risk 时用 decision 着色);
- `token`/`result` 显示在停靠区(同对话)。

关键:节点身份与状态完全来自事件流;前端不发起执行、不改 risk。LiteGraph 仅作渲染(`LGraph`/`LGraphCanvas`,动态 `LiteGraph.registerNodeType` 一个通用"动作节点")。

- [ ] **Step 1: 预取构件 risk 表**:挂载时 `invoke('list_components')` → `{id: risk}` 映射,用于节点配色。
- [ ] **Step 2: 初始化 LiteGraph**:在一个 `<canvas>` 上建 `LGraph`+`LGraphCanvas`;注册一个通用节点类型(标题 + 一个状态色块)。
- [ ] **Step 3: 事件→节点**:`listen("server-event")` 里维护 `Map<call_id, node>`;`tool_status`/`approval_request` 按其 `call_id`/`approval_id` 建/更新节点并 `graph.setDirtyCanvas(true)`;`approval_request` 同时把 card(含 `approval_id`)交给停靠区的 `ApprovalCard`。
- [ ] **Step 4: 启动验证**:切到"工作流",输入一个会用多个工具的任务(如"读 notes 文件并改一行")→运行→画布按工具调用依次出现节点并点亮;遇 L2/L3 节点变琥珀并弹审批卡;批准后变绿。
- [ ] **Step 5: 提交** `git commit -m "feat(ui): LiteGraph workflow canvas driven by the event stream"`

### Task 8: 设置(模型/API 选择)

**Files:**
- Create: `crates/agent-ui/frontend/app/settings.js`

`SettingsView` 挂载时 `invoke('list_providers')` 渲染 provider 列表(id/kind/model/是否默认),当前默认高亮。v1 先做**展示 + 选择本地 provider**;云端 provider 标注"首次外发需审批"(EgressCard 走统一审批卡,完整切换/外发审批接线作为后续——本任务不实现运行时切换执行,仅展示与选择持久化到前端状态)。

- [ ] **Step 1: 实现 `SettingsView`**(列出 providers;选择本地 provider 高亮;云端项显示外发审批提示)。
- [ ] **Step 2: 启动验证**:切到"设置",看到本地 qwen provider(默认高亮)。
- [ ] **Step 3: 提交** `git commit -m "feat(ui): settings view with model/API selection"`

### Task 9: 收尾 — 占位视图 + 删除旧 app.js + 整体冒烟

**Files:**
- Delete: `crates/agent-ui/frontend/app.js`(逻辑已迁入 chat.js;确认 index.html 不再引用)
- Modify: `crates/agent-ui/frontend/styles.css`(画布/审批卡/设置样式补齐)

- [ ] **Step 1: 删除旧 `app.js`**,确认 `index.html` 只引 `app/shell.js`。
- [ ] **Step 2: release 构建 + 启动冒烟**(模型在 :1234):
  - 无控制台黑窗(release);窗口标题中文。
  - 对话视图:流式回答正常。
  - 工作流视图:跑一个多工具任务,节点出现/点亮、L2/L3 弹统一审批卡、批准后执行。
  - 设置视图:provider 列表。
  - 中/英切换生效。
- [ ] **Step 3: 提交** `git commit -m "chore(ui): remove legacy app.js; styles; smoke verified"`

---

## Self-Review(对照 spec / Plan B 范围)

- **应用壳 + 左侧图标导航 + i18n** → Task 4。✓
- **对话视图(IM 气泡 + 流式)** → Task 5。✓
- **LiteGraph 工作流画布,事件流驱动(graph-as-trace),risk 配色** → Task 7(+ Task 1/2 提供 risk 数据)。✓
- **统一审批卡(工具 L2/L3 + EgressCard)** → Task 6。✓
- **模型/API 选择** → Task 2(list_providers)+ Task 8。✓
- **协作/技能/MCP 占位** → Task 4。✓
- **vendored、零构建、离线、无 CDN** → Task 3(+ grep 校验)。✓
- **安全红线**:UI 无执行权(只 invoke 命令)、risk 由后端给(Task 1)、textContent/转义(Task 4/5/6 硬保证 + review)、审批人确认才执行(Task 6)。✓
- **范围外(后续 spec)**:协作 IM/委派树可视化、技能/MCP 管理后台、云端运行时切换 + 完整 EgressCard 外发审批接线、H2 完整加载 UI、按类型传数据(B/C)。
- **审批/调用 id 契约(评审问题①,安全)** → Task 1b(`call_id`/`approval_id` 贯穿;approve/deny 校验 id,不匹配拒绝)+ Task 2 Step 2b(agent-ui 同语义)+ Task 6(卡片传 `approvalId`)。✓
- **节点 key = call_id(评审问题②,trace 忠实)** → Task 7(按 `call_id` 建节点,不并 `tool.action`)。✓
- **egress 卡标 L3(评审问题③,风险呈现一致)** → Task 6(`risk = card.risk ?? "L3"`)。✓
- **类型一致性**:`ComponentView{id,kind,risk,applicability,keywords,input_ports,output_ports}`、命令 `list_components`/`list_providers`、`approve(approval_id)`/`deny(approval_id,reason)`、事件 `token|tool_status{call_id}|approval_request{approval_id}|result|error|cancelled` 跨前后端一致;`ApprovalCard` 字段对齐工具卡与 egress 卡(均带 `approval_id`、risk)。
- **测试现实**:仅 Task 1 是单元测试(后端);前端任务靠 release 启动 + 分步肉眼验证 + review 查 textContent 不变量。headless 环境无法自动 e2e。

---

## Execution Handoff

Plan B 已写入 `docs/superpowers/plans/2026-06-24-agent-workflow-canvas-plan-b-ui.md`。两种执行方式:

1. **Subagent-Driven** — 适合 Task 1(可测后端);前端任务因需启动肉眼验证,subagent 难自验,建议控制者本人实现 + 启动核对。
2. **Inline Execution(推荐)** — 本会话内按 executing-plans 实现:Task 1 走 TDD,前端 Task 3-9 实现后由你我一起启动核对(我无法在 headless 里替你看画布,需要你在窗口确认关键几步)。

注意:Task 3 需要离线获得 LiteGraph/Preact/htm 文件;若不可下载,需你提供或确认从何处取(不走 CDN)。选哪种执行方式?
