//! Tauri desktop shell. The frontend is a WebView (no system permissions); every
//! action goes through Tauri commands into the Rust security kernel, exactly as the
//! architecture requires (single trusted boundary, model has no execution rights).
//!
//! This reuses the agent-runtime IPC *contract* (the ClientRequest/ServerEvent shapes)
//! but the transport is in-process Tauri invoke/emit rather than a socket — so there is
//! no separate UI process. Commands map to start/approve/deny/cancel; the backend emits
//! `server-event` payloads (tool_status / approval_request / result / error) the same
//! way the socket server does.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use agent_core::{ApprovalCard, ConnectorCapability};
use agent_runtime::search::{SearchExecutor, SearxngProvider, WebSearch};
use agent_runtime::{
    component_views, effective_tools, plan_compaction, register_mcp_tools, AgentOutcome,
    AgentSession, CapabilityCatalog, ChatMessage, ComponentRegistry, ComponentView,
    CompositeExecutor, Config, ConversationStore, LlamaProvider, LocalModelConfig, LocalModelServer,
    McpCapabilityCatalog, McpExecutor, McpToolSpec, McpTransport, Model, RiskLevel, ShellExecutor,
    StdioMcpTransport, TokenSink, ToolExecutor, ToolRegistry, ToolSpec, WorkspaceExecutor,
};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio::sync::Mutex;

type HostSession = AgentSession<LlamaProvider, CompositeExecutor>;

const DEFAULT_CONFIG: &str = r#"
[workspace]
root = "."
[model]
default = "qwen-local"
[[model.providers]]
id = "qwen-local"
kind = "local"
endpoint = "http://127.0.0.1:1234"
model = "qwen/qwen3.6-35b-a3b"
"#;

struct AppState {
    config: Config,
    session: Mutex<Option<HostSession>>,
    emitted: Mutex<usize>,
    components: ComponentRegistry,
    /// The self-managed local llama-server (kept alive; killed on app exit). `None` when
    /// no local llama-server/GGUF was discovered (then we fall back to the config endpoint).
    /// Held purely for RAII — dropping it (on app exit) kills the process.
    #[allow(dead_code)]
    model_server: Mutex<Option<LocalModelServer>>,
    /// The endpoint the model gateway should target (the local server, or config fallback).
    model_endpoint: String,
    /// A human label for the active model (shown in the UI).
    model_label: String,
    /// Set true once the local server answers `/health` (model loaded).
    model_ready: Arc<AtomicBool>,
    /// Whether the model's thinking/reasoning is on (Qwen3.x). Off → append `/no_think` so the
    /// model skips the <think> block (faster, no reasoning stream). Default on.
    thinking_enabled: Arc<AtomicBool>,
    /// In-memory working copy of the 对话 transcript (user/assistant text turns). Loaded
    /// from `conversation` on startup so memory survives restarts; compacted when long.
    chat_history: Mutex<Vec<ChatMessage>>,
    /// On-disk JSONL persistence for the 对话 transcript (cross-session memory).
    conversation: ConversationStore,
    /// Connected MCP servers (e.g. baostock), populated in `setup`. Their tools are added to
    /// 对话/工作流 and routed to a shared transport. `Arc` so the mcp-admin tool executor can
    /// reconnect and swap the live set when the agent enables/disables a server via 对话.
    mcp: Arc<Mutex<Vec<McpConn>>>,
    /// 对话 session kept alive only while a proposed plan awaits approval.
    chat_session: Mutex<Option<HostSession>>,
}

/// One connected MCP server: its routing id, a shared transport (Arc so per-request sessions
/// reuse the one long-lived process), discovered tools, and the **local** capability catalog
/// (the server never declares its own risk — kernel red line).
struct McpConn {
    server_id: String,
    transport: Arc<StdioMcpTransport>,
    tools: Vec<McpToolSpec>,
    catalog: McpCapabilityCatalog,
}

/// Environment-dependent status for the settings page. We only report whether the secret is
/// *present* in the process env (never its value); the user sets it in the OS, the agent reads.
#[tauri::command]
fn env_status() -> Value {
    json!({
        "pg_password_set": std::env::var("PG_PASSWORD").map(|v| !v.is_empty()).unwrap_or(false),
    })
}

/// Actually test the PG connection through the connected mcp:pg server (runs `select 1`), so
/// the settings page reflects real connectivity — works whether the password came from the
/// PG_PASSWORD env var or the standard pgpass file. Never sees the password itself.
#[tauri::command]
async fn test_pg(state: State<'_, AppState>) -> Result<Value, String> {
    let (server_id, transport) = {
        let mcp = state.mcp.lock().await;
        let conn = mcp
            .iter()
            .find(|c| c.server_id == "mcp:pg")
            .ok_or("mcp:pg 未连接(检查 servers.json 里它是否 enabled)")?;
        (conn.server_id.clone(), conn.transport.clone())
    };
    let executor = McpExecutor::new(server_id.clone(), transport);
    match executor
        .execute(&server_id, "pg_query", &json!({"sql": "select 1"}))
        .await
    {
        Ok(value) => {
            let text = value
                .pointer("/content/0/text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            // pg_query success serializes {"columns":...,"rows":[[1]],...}.
            Ok(json!({"ok": text.contains("\"rows\""), "detail": text}))
        }
        Err(error) => Ok(json!({"ok": false, "detail": error})),
    }
}

/// The model's load/ready status, for the UI to show "loading / ready".
#[tauri::command]
fn model_status(state: State<'_, AppState>) -> Value {
    json!({
        "ready": state.model_ready.load(Ordering::Relaxed),
        "endpoint": state.model_endpoint,
        "label": state.model_label,
        "thinking": state.thinking_enabled.load(Ordering::Relaxed),
    })
}

/// Toggle the model's thinking/reasoning (Qwen3.x). Off appends `/no_think` per request.
#[tauri::command]
fn set_thinking(state: State<'_, AppState>, on: bool) -> Result<bool, String> {
    state.thinking_enabled.store(on, Ordering::Relaxed);
    Ok(on)
}

/// 本地时钟工具:返回当前系统日期时间。纯只读、L1,模型可自动调用(答"今天几号/星期几")。
struct ClockExecutor;

impl ToolExecutor for ClockExecutor {
    async fn execute(
        &self,
        _tool: &str,
        _action: &str,
        _parameters: &Value,
    ) -> Result<Value, String> {
        let now = chrono::Local::now();
        Ok(json!({
            "iso": now.to_rfc3339(),
            "date": now.format("%Y-%m-%d").to_string(),
            "time": now.format("%H:%M:%S").to_string(),
            "weekday": now.format("%A").to_string(),
        }))
    }
}

/// 代码解释器(通用数据筛分/计算工具,借鉴 Claude Code 的 Bash)。跑一段 Python,stdout 即结果。
/// 子进程 + 120s 超时 + 临时工作目录 + 输出截断 + 无窗口。⚠️ 本质是任意代码执行(内核红线区);
/// 本机自用场景下自动跑,靠上述沙箱兜底——要更严可改成走审批。
struct PythonExecutor;

impl ToolExecutor for PythonExecutor {
    async fn execute(
        &self,
        _tool: &str,
        _action: &str,
        parameters: &Value,
    ) -> Result<Value, String> {
        let code = parameters
            .get("code")
            .and_then(Value::as_str)
            .ok_or("missing string \"code\"")?
            .to_owned();
        let workdir = app_data_dir().unwrap_or_else(|| PathBuf::from(".")).join("py-work");
        let _ = std::fs::create_dir_all(&workdir);
        let mut command = tokio::process::Command::new("python");
        command
            .arg("-X")
            .arg("utf8")
            .arg("-c")
            .arg(&code)
            .current_dir(&workdir)
            // 凭证不进解释器子进程:剥掉 DB 密码(及其它密钥),即使代码被滥用也拿不到凭证 →
            // 无法用 PG 凭证连库/外发。数据库访问只走 pg_query(凭证在内核侧的 MCP 进程)。
            .env_remove("PG_PASSWORD")
            .env_remove("PG_DATABASE")
            .env_remove("TAVILY_API_KEY")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        match tokio::time::timeout(Duration::from_secs(120), command.output()).await {
            Ok(Ok(out)) => {
                let cap = |b: &[u8], n: usize| String::from_utf8_lossy(b).chars().take(n).collect::<String>();
                Ok(json!({
                    "exit_code": out.status.code(),
                    "stdout": cap(&out.stdout, 16_000),
                    "stderr": cap(&out.stderr, 4_000),
                }))
            }
            Ok(Err(e)) => Err(format!("python 启动失败: {e}(确认 python 在 PATH)")),
            Err(_) => Err("python 执行超时(120s)".into()),
        }
    }
}

/// 包装任意执行器,对超大工具结果做截断(microcompact,借鉴 Claude Code),
/// 防止单个工具结果(如全历史 K 线、大文件)把模型上下文撑爆。
struct Bounded<E> {
    inner: E,
    max_chars: usize,
}

impl<E: ToolExecutor + Send + Sync> ToolExecutor for Bounded<E> {
    fn execute(
        &self,
        tool: &str,
        action: &str,
        parameters: &Value,
    ) -> impl std::future::Future<Output = Result<Value, String>> + Send {
        let fut = self.inner.execute(tool, action, parameters);
        let max = self.max_chars;
        async move { fut.await.map(|value| agent_runtime::bound_tool_result(&value, max)) }
    }
}

/// 对话里管理 MCP 的执行器:`mcp_list`(只读)+ `mcp_set_enabled`(写 servers.json + 重连)。
/// 重连后换掉共享的连接集,下次对话即生效。set_enabled 是有副作用动作 → 由门控/计划模式审批。
struct McpAdminExecutor {
    mcp: Arc<Mutex<Vec<McpConn>>>,
}

impl ToolExecutor for McpAdminExecutor {
    fn execute(
        &self,
        tool: &str,
        action: &str,
        parameters: &Value,
    ) -> impl std::future::Future<Output = Result<Value, String>> + Send {
        let known = tool == "mcp_admin";
        let action = action.to_owned();
        let params = parameters.clone();
        let mcp = self.mcp.clone();
        async move {
            if !known {
                return Err(format!("unsupported tool {tool:?}"));
            }
            match action.as_str() {
                "list" => {
                    let connected: Vec<String> =
                        mcp.lock().await.iter().map(|c| c.server_id.clone()).collect();
                    let servers: Vec<Value> = load_or_init_mcp_config()
                        .iter()
                        .map(|cfg| {
                            json!({
                                "id": cfg.id,
                                "transport": cfg.transport,
                                "enabled": cfg.enabled,
                                "connected": connected.contains(&cfg.id),
                            })
                        })
                        .collect();
                    Ok(json!({ "servers": servers }))
                }
                "set_enabled" => {
                    let id = params
                        .get("id")
                        .and_then(Value::as_str)
                        .ok_or("missing string \"id\"")?;
                    let enabled = params
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .ok_or("missing boolean \"enabled\"")?;
                    if !set_server_enabled_in_config(id, enabled) {
                        return Err(format!("no configured MCP server with id {id:?}"));
                    }
                    // Reconnect from the updated config and swap the live set (next 对话 sees it).
                    let conns = connect_mcp_servers().await;
                    let connected_now: Vec<String> =
                        conns.iter().map(|c| c.server_id.clone()).collect();
                    *mcp.lock().await = conns;
                    Ok(json!({"ok": true, "id": id, "enabled": enabled, "connected_now": connected_now}))
                }
                other => Err(format!("unknown mcp_admin action {other:?}")),
            }
        }
    }
}

/// 对话用的**只读对话工具**:取日期 + 联网搜索。**不含文件/Shell**——它们指向 app 自身源码目录、
/// 对一般对话无意义,且读到大文件会撑爆上下文(见 280k token 溢出);文件/Shell 归「工作流」+ 审批。
/// 两者皆 L1,agent 循环自动执行、不打断用户。
fn build_chat_registry() -> ToolRegistry {
    let read_only = Some(ConnectorCapability::read_only());
    let mut registry = ToolRegistry::new();
    registry
        .register(ToolSpec {
            function_name: "get_current_date".into(),
            tool: "clock".into(),
            action: "now".into(),
            description: "获取当前系统日期、时间和星期。回答与今天日期/星期相关的问题时使用。".into(),
            capability: read_only,
            uses_workspace: false,
            parameters_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
        })
        .register(ToolSpec {
            function_name: "web_search".into(),
            tool: "web".into(),
            action: "search".into(),
            description: "联网搜索当前/实时信息(最新事实、新闻、网页)。遇到需要外部最新信息、\
                或自己不确定的问题时,先用它查证再作答,并引用来源。".into(),
            // 只读、无外部副作用(只发查询、不改外部状态)→ L1 自动执行;查询出网前会过 egress 扫描。
            capability: read_only,
            uses_workspace: false,
            parameters_schema: json!({"type":"object","properties":{"query":{"type":"string"}},"required":["query"],"additionalProperties":false}),
        })
        .register(ToolSpec {
            function_name: "mcp_list".into(),
            tool: "mcp_admin".into(),
            action: "list".into(),
            description: "列出已配置的 MCP 服务器及其启用/连接状态。用户问\"有哪些 MCP/工具\"时用。".into(),
            capability: read_only,
            uses_workspace: false,
            parameters_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
        })
        .register(ToolSpec {
            function_name: "mcp_set_enabled".into(),
            tool: "mcp_admin".into(),
            action: "set_enabled".into(),
            description: "启用或禁用一个已配置的 MCP 服务器(写配置并重连)。有副作用,需用户批准:\
                建议在计划模式下提议后由用户确认。".into(),
            // 启用 = 连接新能力源(可能开进程/连网络)→ 标记外部副作用,强制走审批。
            capability: Some(ConnectorCapability {
                declared_read_only: false,
                has_external_side_effect: true,
            }),
            uses_workspace: false,
            parameters_schema: json!({"type":"object","properties":{"id":{"type":"string"},"enabled":{"type":"boolean"}},"required":["id","enabled"]}),
        })
        .register(ToolSpec {
            function_name: "run_python".into(),
            tool: "python".into(),
            action: "run".into(),
            description: "运行一段 Python 做**纯计算/数据处理/筛分**(JOIN、聚合、统计、文本处理等)。\
**不连数据库、不读凭证、无外网**——数据库取数用 pg_query(它支持 JOIN/GROUP BY 聚合,凭证由内核持有);\
把 pg_query 取到的数据放进代码再算。print() 的 stdout 即结果。"
                .into(),
            // 任意代码执行 = L3/High,如实标【有外部副作用】(可读写本地文件)。这让 C.4 六项交集的
            // ceiling 闸门真正生效:bypass(无 Skill 背书)路径会把它剔除,只能经 Skill 背书/审批进入。
            capability: Some(ConnectorCapability { declared_read_only: false, has_external_side_effect: true }),
            uses_workspace: false,
            parameters_schema: json!({"type":"object","properties":{"code":{"type":"string","description":"要执行的 Python 源码"}},"required":["code"]}),
        });
    agent_runtime::register_plan_control_tools(&mut registry);
    registry
}

/// SearXNG 实例地址(默认本机容器);`SEARXNG_URL` 环境变量可覆盖,后续接入设置页。
fn searxng_endpoint() -> String {
    std::env::var("SEARXNG_URL").unwrap_or_else(|_| "http://127.0.0.1:8080".to_owned())
}

/// 自适应引擎集:国际(bing/ddg/brave,SearXNG 端按引擎走代理)+ CN(baidu/sogou/quark/360search,
/// 直连)。任一路被限流,另一路仍出结果。`SEARXNG_ENGINES` 可覆盖,后续接入设置页。
fn searxng_engines() -> Option<String> {
    Some(
        std::env::var("SEARXNG_ENGINES")
            .unwrap_or_else(|_| "bing,duckduckgo,brave,baidu,sogou,quark,360search".to_owned()),
    )
}

/// Build the 对话 read-only tool registry + executor (clock + web + mcp_admin + connected MCP
/// servers). Shared by `chat` and each deep-task sub-step so they expose the same tools.
async fn build_chat_tools(state: &AppState) -> (ToolRegistry, CompositeExecutor) {
    let web_search = WebSearch::new(vec![Box::new(SearxngProvider::new(
        searxng_endpoint(),
        searxng_engines(),
    ))]);
    let mut registry = build_chat_registry();
    let mut executor = CompositeExecutor::new()
        .route("clock", ClockExecutor)
        .route(
            "web",
            Bounded { inner: SearchExecutor::new(web_search), max_chars: 8_000 },
        )
        .route("mcp_admin", McpAdminExecutor { mcp: state.mcp.clone() })
        .route("python", PythonExecutor);
    {
        let mcp = state.mcp.lock().await;
        for conn in mcp.iter() {
            register_mcp_tools(&mut registry, &conn.server_id, &conn.tools, &conn.catalog);
            executor = executor.route(
                conn.server_id.clone(),
                Bounded {
                    inner: McpExecutor::new(conn.server_id.clone(), conn.transport.clone()),
                    max_chars: 24_000,
                },
            );
        }
    }
    (registry, executor)
}

/// SP1 内核暴露门控:用每个工具自带的 capability 建一份本地 CapabilityCatalog(read-only→L1,
/// 有副作用→L3,未知→剔除 fail-closed),再跑 `effective_tools`。对话无 Skill 背书 = 旁路,
/// ceiling=L1 → 只暴露只读工具,有副作用的(如 mcp_set_enabled)被挡在普通对话外(需走计划/技能)。
/// 计划控制工具(todo_write/exit_plan_mode)始终保留,否则计划模式会坏。
/// (工具数还少,暂不做词法收窄;规模上去再接检索器。)
fn kernel_exposed_tools(registry: &ToolRegistry) -> Vec<String> {
    let mut catalog = CapabilityCatalog::new();
    let mut names: Vec<String> = Vec::new();
    for spec in registry.iter() {
        names.push(spec.function_name.clone());
        if let Some(cap) = spec.capability {
            let risk = if cap.has_external_side_effect || !cap.declared_read_only {
                RiskLevel::L3
            } else {
                RiskLevel::L1
            };
            catalog.insert(&spec.function_name, risk, false, &[]);
        }
        // capability=None → 不入 catalog → effective_tools 默认剔除(fail-closed)
    }
    let mut exposed = effective_tools(&catalog, &names, false, None, None, &|_| true);
    for ctrl in ["todo_write", "exit_plan_mode"] {
        let c = ctrl.to_string();
        if names.contains(&c) && !exposed.contains(&c) {
            exposed.push(c);
        }
    }
    exposed
}

/// 对话视图:**只读工具 agent**(自动用 取日期 / 读文件 / [后续]联网搜索 等只读工具作答)。
/// 全是 L1,循环自动跑完不打断;写入/Shell 等危险操作不在此暴露,走「工作流」+ 审批。
/// `plan_mode` 为 true 时,agent 会先提计划(PlanProposed)等待前端调用 approve_plan/reject_plan。
/// `deep` 为 true 时,走分块执行:分解 → 每子任务独立 bounded session → 汇总。
#[tauri::command]
async fn chat(app: AppHandle, state: State<'_, AppState>, message: String) -> Result<Value, String> {
    // 就绪门控:模型未真正就绪(权重加载或 slots 未起)时直接提示,避免 503 "Loading model"。
    if !state.model_ready.load(Ordering::Relaxed) {
        return Ok(json!({"kind":"text","text":"模型还在加载中,请稍候几秒再发送。"}));
    }
    // thinking 关时给消息追加 /no_think(Qwen3.x 据此跳过 <think>,更快、无推理流)。
    let message = if state.thinking_enabled.load(Ordering::Relaxed) {
        message
    } else {
        format!("{message}\n\n/no_think")
    };
    // 自动路由(无手动模式开关,借鉴 Claude Code):结构化多段(≥2 个【…】/## 段)或过大的输入
    // → 走分块执行;否则普通对话。模型/内核自己判断走哪条路。
    let auto_deep = agent_runtime::structural_split(&message).len() >= 2
        || message.chars().count() > 12_000;
    if auto_deep {
        return run_deep_task(&app, &state, &message).await;
    }
    // 对话只挂只读对话工具(时钟 + 联网搜索);文件/Shell 不在此 → 不会读到大文件撑爆上下文。
    let (registry, executor) = build_chat_tools(&state).await;
    // SP1 内核暴露门控:只把能力合规的子集暴露给模型(旁路 ceiling=L1,有副作用工具挡在普通对话外)。
    let exposed = kernel_exposed_tools(&registry);
    let model = LlamaProvider::new(&state.model_endpoint, &state.model_label, 0.3);
    let mut session = AgentSession::new(model, registry, executor);
    // Stream the answer live (only `content` is streamed; reasoning is filtered by the
    // accumulator), so a long generation shows progress instead of a frozen "思考中…".
    session.set_streaming(true);
    session.set_allowed_tools(exposed);
    // Seed prior turns so follow-ups have context; history is plain text (no tool messages).
    let history = state.chat_history.lock().await.clone();
    let forwarders = begin_chat_stream(&app, &mut session);
    let outcome = session.start_with_history(history, &message).await;
    end_chat_stream(&mut session, forwarders).await;
    let outcome = outcome.map_err(|e| e.to_string())?;
    finish_chat_turn(&state, session, &message, outcome).await
}

/// Translate an outcome into the frontend reply and persist memory. On `PlanProposed`,
/// keep the session alive for approval; otherwise record the exchange + compact.
/// Truncate text to `max` chars with a marker. Reasoning models occasionally dump a huge
/// `reasoning_content` as the answer; capping keeps it from flooding the UI and (more
/// importantly) from bloating cross-session memory until the next turn overflows the context.
fn cap_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}\n…(内容过长已截断)")
}

/// Per-message caps: what the user sees vs what we persist as memory (tighter, since memory
/// is re-seeded into every later prompt).
const CHAT_DISPLAY_MAX_CHARS: usize = 16_000;
const CHAT_MEMORY_MAX_CHARS: usize = 6_000;

async fn finish_chat_turn(
    state: &State<'_, AppState>,
    session: HostSession,
    message: &str,
    outcome: AgentOutcome,
) -> Result<Value, String> {
    match outcome {
        AgentOutcome::PlanProposed { plan, todos, .. } => {
            *state.chat_session.lock().await = Some(session);
            Ok(json!({"kind":"plan","plan":plan,"todos":todos}))
        }
        AgentOutcome::Responded { response, .. } => {
            let response = cap_text(&response, CHAT_DISPLAY_MAX_CHARS);
            record_chat_exchange(state, message, &response).await;
            Ok(json!({"kind":"text","text":response}))
        }
        AgentOutcome::AwaitingApproval { .. } => Ok(
            json!({"kind":"text","text":"这个请求需要有副作用的操作,请在「工作流」视图中执行。"}),
        ),
        AgentOutcome::Failed { reason, .. } => Err(reason),
    }
}

async fn record_chat_exchange(state: &State<'_, AppState>, message: &str, reply: &str) {
    // Persist a tighter cap than what we display — memory is re-seeded into every later prompt,
    // so one oversized turn must not be able to grow the context until it overflows.
    let user_turn = ChatMessage::new("user", &cap_text(message, CHAT_MEMORY_MAX_CHARS));
    let assistant_turn = ChatMessage::new("assistant", &cap_text(reply, CHAT_MEMORY_MAX_CHARS));
    {
        let mut history = state.chat_history.lock().await;
        history.push(user_turn.clone());
        history.push(assistant_turn.clone());
    }
    let _ = state.conversation.append_turn(&user_turn, &assistant_turn);
    compact_chat_if_needed(state).await;
}

/// Decompose → run each sub-task in its OWN bounded session → assemble. Emits `chat-step`
/// progress events so the UI shows a live checklist. No single step holds the whole task, so
/// the context can't overflow.
async fn run_deep_task(
    app: &AppHandle,
    state: &State<'_, AppState>,
    message: &str,
) -> Result<Value, String> {
    let mut planner = LlamaProvider::new(&state.model_endpoint, &state.model_label, 0.2);
    // A huge structured input (e.g. a ~52k-token report template) can't be fed to the model
    // just to decompose it — split it deterministically by its own 【…】/## section markers
    // (no model, no overflow). Fall back to model decomposition for small/unstructured tasks.
    let steps = {
        let structural = agent_runtime::structural_split(message);
        if structural.len() >= 2 {
            structural
        } else {
            agent_runtime::decompose_task(&mut planner, message, 10)
                .await
                .map_err(|e| format!("分解失败:{e}"))?
        }
    };
    let titles: Vec<String> = steps.iter().map(|s| s.title.clone()).collect();
    let _ = app.emit("chat-step", json!({"phase":"plan","titles":titles}));

    let mut parts: Vec<String> = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        let _ = app.emit("chat-step", json!({"phase":"run","index":index,"title":step.title}));
        let (registry, executor) = build_chat_tools(state).await;
        let model = LlamaProvider::new(&state.model_endpoint, &state.model_label, 0.3);
        let mut session = AgentSession::new(model, registry, executor);
        // Stream so the model's reasoning can be shown live (chat-thinking). The section's
        // answer text comes from the returned outcome (not the token stream), so the content
        // channel is just drained — only reasoning is surfaced during a deep task.
        session.set_streaming(true);
        let (sink, mut content_rx, mut reasoning_rx) = TokenSink::channel_with_reasoning();
        session.set_token_sink(sink);
        let a_think = app.clone();
        let h_think = tokio::spawn(async move {
            while let Some(text) = reasoning_rx.recv().await {
                let _ = a_think.emit("chat-thinking", json!({ "text": text }));
            }
        });
        let h_drain = tokio::spawn(async move { while content_rx.recv().await.is_some() {} });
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
        let outcome = session.start(&seeded).await;
        session.set_token_sink(TokenSink::none());
        let _ = h_think.await;
        let _ = h_drain.await;
        let text = match outcome.map_err(|e| e.to_string())? {
            AgentOutcome::Responded { response, .. } => response,
            AgentOutcome::Failed { reason, .. } => format!("(本步失败:{reason})"),
            _ => "(本步未产出)".to_owned(),
        };
        parts.push(cap_text(&text, CHAT_MEMORY_MAX_CHARS));
        let _ = app.emit("chat-step", json!({"phase":"done","index":index}));
    }

    let _ = app.emit("chat-step", json!({"phase":"assemble"}));
    let report = agent_runtime::assemble_report(&mut planner, message, &parts)
        .await
        .map_err(|e| e.to_string())?;
    let report = cap_text(&report, CHAT_DISPLAY_MAX_CHARS);
    record_chat_exchange(state, message, &report).await;
    Ok(json!({"kind":"text","text":report}))
}

/// Approve the pending 对话 plan and resume execution.
#[tauri::command]
async fn approve_plan(state: State<'_, AppState>) -> Result<Value, String> {
    let mut session = state
        .chat_session
        .lock()
        .await
        .take()
        .ok_or("no plan awaiting approval")?;
    let outcome = session.approve_plan().await.map_err(|e| e.to_string())?;
    finish_chat_turn(&state, session, "(已批准计划)", outcome).await
}

/// Reject the pending 对话 plan; the agent will revise.
#[tauri::command]
async fn reject_plan(state: State<'_, AppState>, reason: String) -> Result<Value, String> {
    let mut session = state
        .chat_session
        .lock()
        .await
        .take()
        .ok_or("no plan awaiting approval")?;
    let outcome = session
        .reject_plan(&reason)
        .await
        .map_err(|e| e.to_string())?;
    finish_chat_turn(&state, session, "(已拒绝计划)", outcome).await
}

/// Borrowed from Claude Code's compaction: when 对话 memory exceeds the trigger, summarize the
/// oldest turns into one note via the model and keep the most recent turns verbatim, then
/// rewrite the on-disk transcript so the saved memory shrinks too.
async fn compact_chat_if_needed(state: &State<'_, AppState>) {
    let history = state.chat_history.lock().await.clone();
    let Some((older, recent)) = plan_compaction(&history) else {
        return;
    };
    let transcript = older
        .iter()
        .filter_map(|m| m.content.as_deref().map(|c| format!("{}: {}", m.role, c)))
        .collect::<Vec<_>>()
        .join("\n");
    let mut model = LlamaProvider::new(&state.model_endpoint, &state.model_label, 0.2);
    let prompt = vec![
        ChatMessage::new(
            "system",
            "把下面的对话历史压缩成简洁摘要,保留关键事实、用户偏好和未完结的话题,用要点列出。",
        ),
        ChatMessage::new("user", &transcript),
    ];
    let summary = match model.complete(&prompt, &serde_json::json!([])).await {
        Ok(turn) => turn.content.unwrap_or_default(),
        Err(_) => return, // 压缩失败就保持原样,不影响对话
    };
    if summary.trim().is_empty() {
        return;
    }
    let mut compacted = vec![ChatMessage::new(
        "assistant",
        format!("(早前对话摘要)\n{summary}"),
    )];
    compacted.extend(recent);
    {
        let mut guard = state.chat_history.lock().await;
        *guard = compacted.clone();
    }
    let _ = state.conversation.rewrite(&compacted);
}

/// Read-only: the component palette (each component's id/kind/kernel-risk/description).
#[tauri::command]
fn list_components(state: State<'_, AppState>) -> Vec<ComponentView> {
    component_views(&state.components)
}

/// Read-only: the configured model/API providers, marking the default.
#[tauri::command]
fn list_providers(state: State<'_, AppState>) -> Vec<Value> {
    state
        .config
        .model
        .providers
        .iter()
        .map(|provider| {
            json!({
                "id": provider.id,
                "kind": format!("{:?}", provider.kind),
                "model": provider.model,
                "is_default": provider.id == state.config.model.default,
            })
        })
        .collect()
}

/// Read-only: every **configured** MCP server (enabled or not) with its connection state and,
/// when connected, its discovered tools — for the MCP management view. Tool capability/risk is
/// kernel-owned and not exposed here as declarable.
#[tauri::command]
async fn list_mcp(state: State<'_, AppState>) -> Result<Value, String> {
    let mcp = state.mcp.lock().await;
    let servers: Vec<Value> = load_or_init_mcp_config()
        .iter()
        .map(|cfg| {
            let conn = mcp.iter().find(|c| c.server_id == cfg.id);
            json!({
                "server_id": cfg.id,
                "enabled": cfg.enabled,
                "connected": conn.is_some(),
                "tool_count": conn.map(|c| c.tools.len()).unwrap_or(0),
                "tools": conn
                    .map(|c| {
                        c.tools
                            .iter()
                            .map(|tool| json!({"name": tool.name, "description": tool.description}))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default(),
            })
        })
        .collect();
    Ok(json!({ "servers": servers }))
}

#[tauri::command]
async fn start_task(
    app: AppHandle,
    state: State<'_, AppState>,
    task: String,
) -> Result<(), String> {
    let mut session = build_session(&state.config, &state.model_endpoint, &state.model_label)
        .map_err(|e| e.to_string())?;
    // llama-server streaming here is driven non-streamed for now (the gateway's streaming
    // path is endpoint-sensitive); the model is fast, so at-once replies are fine.
    session.set_streaming(false);
    *state.emitted.lock().await = 0;
    let forwarder = begin_stream(&app, &mut session);
    let outcome = session.start(&task).await;
    end_stream(&mut session, forwarder).await;
    let outcome = outcome.map_err(|e| e.to_string())?;
    emit_outcome(&app, &state, &outcome).await;
    *state.session.lock().await = Some(session);
    Ok(())
}

#[tauri::command]
async fn approve(
    app: AppHandle,
    state: State<'_, AppState>,
    approval_id: String,
) -> Result<(), String> {
    let mut guard = state.session.lock().await;
    let session = guard.as_mut().ok_or("no active session")?;
    // Verify the id matches the pending call before authorizing (no batch/stale approval).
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

#[tauri::command]
async fn deny(
    app: AppHandle,
    state: State<'_, AppState>,
    approval_id: String,
    reason: String,
) -> Result<(), String> {
    let mut guard = state.session.lock().await;
    let session = guard.as_mut().ok_or("no active session")?;
    if session.pending_approval_id().as_deref() != Some(&approval_id) {
        return Err("stale or mismatched approval id".into());
    }
    let forwarder = begin_stream(&app, session);
    let outcome = session.deny(&reason).await;
    end_stream(session, forwarder).await;
    let outcome = outcome.map_err(|e| e.to_string())?;
    emit_outcome(&app, &state, &outcome).await;
    Ok(())
}

/// Attach a live `TokenSink` to the session and spawn a task that forwards each streamed
/// fragment to the WebView as a `token` event, so the model's answer appears live instead
/// of all at once. Pair with `end_stream` once the turn finishes.
fn begin_stream(app: &AppHandle, session: &mut HostSession) -> tokio::task::JoinHandle<()> {
    let (sink, mut tokens) = TokenSink::channel();
    session.set_token_sink(sink);
    let app_tokens = app.clone();
    tokio::spawn(async move {
        while let Some(text) = tokens.recv().await {
            let _ = app_tokens.emit("server-event", json!({ "type": "token", "text": text }));
        }
    })
}

/// Drop the session's token sink so the channel closes, then wait for the forwarder to
/// drain the last fragments and exit.
async fn end_stream(session: &mut HostSession, forwarder: tokio::task::JoinHandle<()>) {
    session.set_token_sink(TokenSink::none());
    let _ = forwarder.await;
}

/// Like `begin_stream`, but for 对话: forwards answer fragments as `chat-token` AND the
/// model's live reasoning as `chat-thinking` (separate channel — never mixed into the
/// answer), so the chat view can show a Codex-style scrolling "thinking" preview.
fn begin_chat_stream(
    app: &AppHandle,
    session: &mut HostSession,
) -> (tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>) {
    let (sink, mut content_rx, mut reasoning_rx) = TokenSink::channel_with_reasoning();
    session.set_token_sink(sink);
    let a_content = app.clone();
    let h_content = tokio::spawn(async move {
        while let Some(text) = content_rx.recv().await {
            let _ = a_content.emit("chat-token", json!({ "text": text }));
        }
    });
    let a_think = app.clone();
    let h_think = tokio::spawn(async move {
        while let Some(text) = reasoning_rx.recv().await {
            let _ = a_think.emit("chat-thinking", json!({ "text": text }));
        }
    });
    (h_content, h_think)
}

/// Close the 对话 stream: drop the sink (closes both channels) and drain both forwarders.
async fn end_chat_stream(
    session: &mut HostSession,
    forwarders: (tokio::task::JoinHandle<()>, tokio::task::JoinHandle<()>),
) {
    session.set_token_sink(TokenSink::none());
    let _ = forwarders.0.await;
    let _ = forwarders.1.await;
}

#[tauri::command]
async fn cancel(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let mut guard = state.session.lock().await;
    if let Some(session) = guard.as_mut() {
        session.cancel().map_err(|e| e.to_string())?;
    }
    let _ = app.emit("server-event", json!({ "type": "cancelled" }));
    Ok(())
}

/// Emit newly recorded audit entries as `tool_status`, then the terminal/pause event —
/// the same translation the socket server performs.
async fn emit_outcome(app: &AppHandle, state: &AppState, outcome: &AgentOutcome) {
    let audit = outcome.audit();
    let mut emitted = state.emitted.lock().await;
    for record in &audit[*emitted..] {
        let _ = app.emit(
            "server-event",
            json!({
                "type": "tool_status",
                "call_id": record.call_id,
                "tool": record.tool,
                "action": record.action,
                "decision": record.decision,
                "detail": record.detail,
            }),
        );
    }
    *emitted = audit.len();

    let event = match outcome {
        AgentOutcome::Responded { response, .. } => json!({
            "type": "result",
            "response": response,
            "evidence": outcome.completion_evidence().executed_actions,
        }),
        AgentOutcome::AwaitingApproval { card, .. } => {
            // approval_id = the awaiting call's id (recorded on the needs_approval entry);
            // also embedded in the card so the frontend's single `card` prop carries it.
            let approval_id = audit
                .iter()
                .rev()
                .find(|record| record.decision == "needs_approval")
                .map(|record| record.call_id.clone())
                .unwrap_or_default();
            let mut card_value = card_to_value(card);
            card_value["approval_id"] = json!(approval_id);
            json!({"type":"approval_request","approval_id": approval_id, "card": card_value})
        }
        AgentOutcome::PlanProposed { plan, todos, .. } => {
            json!({"type":"plan_proposed","plan": plan, "todos": todos})
        }
        AgentOutcome::Failed { reason, .. } => json!({"type":"error","message":reason}),
    };
    let _ = app.emit("server-event", event);
}

fn card_to_value(card: &ApprovalCard) -> Value {
    json!({
        "tool": card.tool,
        "action": card.action,
        "parameters": card.parameters,
        "risk": card.risk,
        "reasons": card.reasons,
    })
}

fn build_session(config: &Config, endpoint: &str, model_name: &str) -> anyhow::Result<HostSession> {
    let root = config.workspace.root.clone();
    let model = LlamaProvider::new(endpoint, model_name, 0.1);
    let registry = build_registry(&root);
    let executor = CompositeExecutor::new()
        .route("fs", WorkspaceExecutor::new(&root)?)
        .route("shell", ShellExecutor::new(&root, Duration::from_secs(30)));
    Ok(AgentSession::new(model, registry, executor))
}

fn build_registry(root: &str) -> ToolRegistry {
    let read_only = Some(ConnectorCapability::read_only());
    let local_write = Some(ConnectorCapability {
        declared_read_only: false,
        has_external_side_effect: false,
    });
    let mut registry = ToolRegistry::with_workspace(root);
    registry
        .register(ToolSpec {
            function_name: "list_files".into(),
            tool: "fs".into(),
            action: "list".into(),
            description: "List every file in the workspace.".into(),
            capability: read_only,
            uses_workspace: false,
            parameters_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
        })
        .register(ToolSpec {
            function_name: "read_file".into(),
            tool: "fs".into(),
            action: "read".into(),
            description: "Read a workspace file by relative path.".into(),
            capability: read_only,
            uses_workspace: true,
            parameters_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"],"additionalProperties":false}),
        })
        .register(ToolSpec {
            function_name: "search_text".into(),
            tool: "fs".into(),
            action: "search".into(),
            description: "Find files whose contents contain a substring.".into(),
            capability: read_only,
            uses_workspace: false,
            parameters_schema: json!({"type":"object","properties":{"needle":{"type":"string"}},"required":["needle"],"additionalProperties":false}),
        })
        .register(ToolSpec {
            function_name: "apply_patch".into(),
            tool: "fs".into(),
            action: "patch".into(),
            description: "Replace an exact unique substring in a workspace file.".into(),
            capability: local_write,
            uses_workspace: true,
            parameters_schema: json!({"type":"object","properties":{"path":{"type":"string"},"expected":{"type":"string"},"replacement":{"type":"string"}},"required":["path","expected","replacement"],"additionalProperties":false}),
        })
        .register(ToolSpec {
            function_name: "run_shell".into(),
            tool: "shell".into(),
            action: "run".into(),
            description: "Run a shell command in the workspace.".into(),
            capability: local_write,
            uses_workspace: false,
            parameters_schema: json!({"type":"object","properties":{"command":{"type":"string"}},"required":["command"],"additionalProperties":false}),
        });
    registry
}

/// Build the component palette from the same tool registry the session uses.
fn build_component_registry(config: &Config) -> ComponentRegistry {
    ComponentRegistry::from_tools(&build_registry(&config.workspace.root))
}

fn load_config() -> Config {
    let source = std::env::var("AGENT_CONFIG")
        .ok()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .or_else(|| std::fs::read_to_string("agent.toml").ok())
        .unwrap_or_else(|| DEFAULT_CONFIG.to_owned());
    Config::from_toml(&source).expect("valid agent configuration")
}

/// Isolated port for our self-managed llama-server (away from LM Studio's 1234).
const LOCAL_MODEL_PORT: u16 = 18234;

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path);
            }
        }
    }
}

fn newest_named(root: &Path, name: &str) -> Option<PathBuf> {
    let mut files = Vec::new();
    walk(root, &mut files);
    files
        .into_iter()
        .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some(name))
        .max_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
}

fn find_qwen_gguf(root: &Path) -> Option<PathBuf> {
    let mut files = Vec::new();
    walk(root, &mut files);
    let ggufs: Vec<PathBuf> = files
        .into_iter()
        .filter(|p| {
            let n = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_lowercase();
            n.ends_with(".gguf") && n.contains("qwen") && !n.contains("mmproj")
        })
        .collect();
    // Prefer the Q4_K_M quant the design names as the baseline.
    ggufs
        .iter()
        .find(|p| p.to_string_lossy().to_lowercase().contains("q4_k_m"))
        .cloned()
        .or_else(|| ggufs.into_iter().next())
}

/// Vendor dirs holding the CUDA runtime DLLs (cudart/cublas) that ggml-cuda.dll needs;
/// LM Studio keeps them outside the backend dir.
fn cuda_vendor_dirs(home: &Path) -> Vec<PathBuf> {
    let vendor = home.join(".lmstudio/extensions/backends/vendor");
    let mut dirs = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&vendor) {
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let has_cudart = std::fs::read_dir(&dir).map(|mut files| {
                files.any(|e| {
                    e.ok()
                        .and_then(|e| e.file_name().into_string().ok())
                        .map(|n| n.to_lowercase().starts_with("cudart64"))
                        .unwrap_or(false)
                })
            });
            if matches!(has_cudart, Ok(true)) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

/// The app's OWN self-contained runtime/model home: `%LOCALAPPDATA%\DesktopAgent`.
/// `runtime/llama-server.exe` (+ its CUDA DLLs alongside) and `models/*.gguf` live here,
/// downloaded/managed by the app — no dependency on any other program (e.g. LM Studio).
fn app_data_dir() -> Option<PathBuf> {
    std::env::var("LOCALAPPDATA")
        .ok()
        .map(|p| PathBuf::from(p).join("DesktopAgent"))
}

/// Discover the local model runtime. **Prefers the app's own bundled `llama-server` + GGUF**
/// (fully self-contained); only falls back to an LM Studio-bundled copy if the app's own
/// runtime is absent, so existing machines keep working until the model is bundled too.
/// `None` if neither a binary nor a model can be found (we then use the config endpoint).
fn discover_local_model() -> Option<LocalModelConfig> {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok()
        .map(PathBuf::from);

    // 1) The app's own runtime (preferred — independent of LM Studio).
    let own_bin = app_data_dir()
        .map(|d| d.join("runtime").join("llama-server.exe"))
        .filter(|p| p.exists());
    let own_model = app_data_dir().and_then(|d| find_qwen_gguf(&d.join("models")));

    // 2) LM Studio fallback (legacy; used only when the app's own copy is missing).
    let lm_bin = home
        .as_ref()
        .and_then(|h| newest_named(&h.join(".lmstudio/extensions/backends"), "llama-server.exe"));
    let lm_model = home
        .as_ref()
        .and_then(|h| find_qwen_gguf(&h.join(".lmstudio/models")));

    let using_own_bin = own_bin.is_some();
    let server_bin = own_bin.or(lm_bin)?;
    let model_gguf = own_model.or(lm_model)?;

    // Our own binary ships its CUDA DLLs alongside it (resolved via the exe's own dir on
    // PATH), so no extra dirs are needed there; the LM Studio binary keeps them in a
    // separate vendor dir that must be added to PATH.
    let extra_path_dirs = if using_own_bin {
        Vec::new()
    } else {
        home.as_deref().map(cuda_vendor_dirs).unwrap_or_default()
    };

    Some(LocalModelConfig {
        server_bin,
        model_gguf,
        port: LOCAL_MODEL_PORT,
        // 48k context: big enough to read a large pasted task (e.g. a ~41k-token report
        // template) for 深度任务 decomposition, yet still fits in 24GB VRAM next to the ~20GB
        // model so the KV cache doesn't spill to CPU (128k filled VRAM → spill → ~0.4 tok/s).
        // Each decomposed step then runs in its own small context.
        // NOTE: requires the cuda-13.3 (Blackwell/sm_120) llama.cpp build — the cuda-12.4 build
        // runs an RTX 5090 at ~0.4 tok/s vs ~140 tok/s on 13.3.
        ctx_size: Some(49_152),
        // A high layer count offloads all transformer layers to GPU on the prebuilt build
        // ("999" is accepted; "all" is not universally parsed).
        gpu_layers: Some("999".into()),
        extra_path_dirs,
    })
}

/// Locate the bundled baostock MCP server script (next to the exe when packaged, or under
/// the crate dir in dev where the app is launched with that working directory).
/// One MCP server declared in `servers.json`. The local config — not the server — decides
/// whether it connects (`enabled`) and whether its tools are treated as read-only (capability
/// stays kernel-owned; the server never declares its own risk).
struct McpServerConfig {
    id: String,
    transport: String, // "stdio" | "http" (only stdio connects in v1)
    command: String,
    args: Vec<String>,
    #[allow(dead_code)]
    url: String,
    enabled: bool,
    read_only: bool,
    /// For a *mixed* server (read_only=false) like `claude mcp serve`, the subset of tool names
    /// that are safe read-only ops (Read/Grep/Glob/WebFetch/WebSearch). These get a read-only
    /// capability (auto-run); every OTHER tool is deliberately left out of the catalog so the
    /// kernel sees "unknown capability" and escalates it to approval (Bash/Write/Edit/…). Empty
    /// for single-purpose servers (their `read_only` flag governs all tools).
    read_only_tools: Vec<String>,
}

fn parse_server(value: &Value) -> Option<McpServerConfig> {
    Some(McpServerConfig {
        id: value.get("id")?.as_str()?.to_owned(),
        transport: value
            .get("transport")
            .and_then(Value::as_str)
            .unwrap_or("stdio")
            .to_owned(),
        command: value
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        args: value
            .get("args")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
        url: value
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        enabled: value.get("enabled").and_then(Value::as_bool).unwrap_or(true),
        read_only: value
            .get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        read_only_tools: value
            .get("read_only_tools")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// `%LOCALAPPDATA%\DesktopAgent\mcp\servers.json` — the app-owned MCP server registry.
fn mcp_config_path() -> PathBuf {
    app_data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("mcp")
        .join("servers.json")
}

/// The seed config written on first run: baostock (免 key A股行情) + the read-only PG quant
/// library (needs PG_PASSWORD in the environment; connects lazily, fails gracefully without it).
fn default_mcp_config_json() -> Value {
    json!({"servers": [
        {
            "id": "mcp:baostock",
            "transport": "stdio",
            "command": "python",
            "args": ["mcp/baostock_mcp.py"],
            "enabled": true,
            "read_only": true
        },
        {
            "id": "mcp:pg",
            "transport": "stdio",
            "command": "python",
            "args": ["mcp/pg_mcp.py"],
            "enabled": true,
            "read_only": true
        }
        // NB: `claude mcp serve` (Claude Code as a tool provider) is deliberately NOT seeded here.
        // It is the whole Anthropic-coupled Claude Code binary (account auth, telemetry, its own
        // tool execution we can't gate from inside) — a black box that violates the model-agnostic,
        // kernel-first design. A *mixed* external server can still be added by hand with a
        // `read_only_tools` subset (safe tools auto-run; everything else escalates to approval),
        // but only once delegation + the audit chain wrap the MCP call entry.
    ]})
}

/// Load the MCP server registry, writing the default on first run. An unparseable file is
/// left untouched (we fall back to defaults in memory rather than clobber the user's edits).
fn load_or_init_mcp_config() -> Vec<McpServerConfig> {
    let path = mcp_config_path();
    let value = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str::<Value>(&text).unwrap_or_else(|_| {
            eprintln!("mcp servers.json is unparseable; using defaults without overwriting it");
            default_mcp_config_json()
        }),
        Err(_) => {
            let value = default_mcp_config_json();
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap_or_default());
            value
        }
    };
    value
        .get("servers")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(parse_server).collect())
        .unwrap_or_default()
}

/// Flip a configured server's `enabled` flag in servers.json, preserving everything else.
/// Returns whether a server with that id was found.
fn set_server_enabled_in_config(id: &str, enabled: bool) -> bool {
    let path = mcp_config_path();
    let mut value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(default_mcp_config_json);
    // The model often drops the "mcp:" prefix ("baostock" vs "mcp:baostock"); match either way.
    let norm = |s: &str| s.strip_prefix("mcp:").unwrap_or(s).to_owned();
    let want = norm(id);
    let mut found = false;
    if let Some(servers) = value.get_mut("servers").and_then(Value::as_array_mut) {
        for server in servers.iter_mut() {
            if server
                .get("id")
                .and_then(Value::as_str)
                .map(|sid| norm(sid) == want)
                .unwrap_or(false)
            {
                server["enabled"] = json!(enabled);
                found = true;
            }
        }
    }
    if found {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&path, serde_json::to_string_pretty(&value).unwrap_or_default());
    }
    found
}

/// Resolve a relative file argument (e.g. a bundled `mcp/foo.py`) against the cwd, then the
/// exe dir, so a packaged app finds bundled scripts. Non-path args (flags) pass through.
fn resolve_mcp_arg(arg: &str) -> String {
    let path = PathBuf::from(arg);
    if path.is_absolute() || path.exists() {
        return arg.to_owned();
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(&path);
            if candidate.exists() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    arg.to_owned()
}

/// Connect every **enabled** MCP server from `servers.json`. Each becomes a set of gated tools
/// whose capability is set **locally** (read-only data fetch → L1), never by the server.
/// Failures are non-fatal — the agent just runs without that server's tools.
async fn connect_mcp_servers() -> Vec<McpConn> {
    let mut conns = Vec::new();
    for cfg in load_or_init_mcp_config() {
        if !cfg.enabled {
            continue;
        }
        if cfg.transport != "stdio" {
            eprintln!(
                "MCP server {} transport {:?} not yet supported (stdio only in v1)",
                cfg.id, cfg.transport
            );
            continue;
        }
        let args: Vec<String> = cfg.args.iter().map(|a| resolve_mcp_arg(a)).collect();
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        match StdioMcpTransport::connect(&cfg.command, &arg_refs).await {
            Ok(transport) => {
                let transport = Arc::new(transport);
                let tools = transport.list_tools().await.unwrap_or_default();
                if !tools.is_empty() {
                    // Capability comes from the local config, never the server (kernel red line).
                    // - read_only server  → every tool read-only (baostock/pg).
                    // - mixed server with read_only_tools → only those tools are read-only;
                    //   all others are OMITTED so the kernel escalates them to approval (CC's
                    //   Bash/Write/Edit). This is how "expose all of CC's tools" stays safe.
                    // - mixed server, no list → every tool {not-read-only, no-side-effect}.
                    let catalog: McpCapabilityCatalog = tools
                        .iter()
                        .filter_map(|t| {
                            if cfg.read_only {
                                Some((t.name.clone(), ConnectorCapability::read_only()))
                            } else if !cfg.read_only_tools.is_empty() {
                                cfg.read_only_tools
                                    .iter()
                                    .any(|name| name.eq_ignore_ascii_case(&t.name))
                                    .then(|| (t.name.clone(), ConnectorCapability::read_only()))
                            } else {
                                Some((
                                    t.name.clone(),
                                    ConnectorCapability {
                                        declared_read_only: false,
                                        has_external_side_effect: false,
                                    },
                                ))
                            }
                        })
                        .collect();
                    conns.push(McpConn {
                        server_id: cfg.id.clone(),
                        transport,
                        tools,
                        catalog,
                    });
                }
            }
            Err(error) => eprintln!("MCP server {} connect failed: {error}", cfg.id),
        }
    }
    conns
}

/// Where the 对话 transcript is persisted (cross-session memory). Under the app's own data
/// dir; falls back to the current dir if `%LOCALAPPDATA%` is unavailable.
fn conversation_path() -> PathBuf {
    app_data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("conversations")
        .join("default.jsonl")
}

fn fallback_endpoint(config: &Config) -> String {
    config
        .model
        .providers
        .iter()
        .find(|p| p.id == config.model.default)
        .map(|p| p.endpoint.clone())
        .unwrap_or_else(|| "http://127.0.0.1:8080".to_owned())
}

fn main() {
    let config = load_config();
    let components = build_component_registry(&config);

    // Self-managed local model (design: "local Qwen through llama.cpp"), isolated from LM
    // Studio. Spawn our own llama-server; if none is discovered, fall back to the config
    // endpoint. The 35B GGUF takes tens of seconds to load — readiness is polled in setup.
    let discovered = discover_local_model();
    let is_local = discovered.is_some();
    let model_ready = Arc::new(AtomicBool::new(false));
    let (model_server, model_endpoint, model_label) = match &discovered {
        Some(cfg) => {
            let label = format!(
                "{} (本地)",
                cfg.model_gguf
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("local")
            );
            match LocalModelServer::spawn(cfg) {
                Ok(server) => {
                    let endpoint = server.endpoint();
                    (Some(server), endpoint, label)
                }
                Err(error) => {
                    eprintln!("local llama-server spawn failed: {error}");
                    (
                        None,
                        fallback_endpoint(&config),
                        format!("{label} · 启动失败"),
                    )
                }
            }
        }
        None => (
            None,
            fallback_endpoint(&config),
            "未发现本地模型".to_owned(),
        ),
    };

    let ready_setup = model_ready.clone();
    let endpoint_setup = model_endpoint.clone();
    let conversation = ConversationStore::new(conversation_path());
    // Cap each persisted turn on load (an older oversized reasoning dump could otherwise
    // overflow the context as soon as it's re-seeded), and rewrite the trimmed transcript.
    let mut initial_history = conversation.load();
    let mut trimmed = false;
    for message in &mut initial_history {
        if let Some(content) = &message.content {
            if content.chars().count() > CHAT_MEMORY_MAX_CHARS {
                message.content = Some(cap_text(content, CHAT_MEMORY_MAX_CHARS));
                trimmed = true;
            }
        }
    }
    if trimmed {
        let _ = conversation.rewrite(&initial_history);
    }

    tauri::Builder::default()
        .manage(AppState {
            config,
            session: Mutex::new(None),
            emitted: Mutex::new(0),
            components,
            model_server: Mutex::new(model_server),
            model_endpoint,
            model_label,
            model_ready,
            thinking_enabled: Arc::new(AtomicBool::new(true)),
            // Cross-session 对话 memory: load the persisted transcript so a restart resumes it.
            chat_history: Mutex::new(initial_history),
            conversation,
            mcp: Arc::new(Mutex::new(Vec::new())),
            chat_session: Mutex::new(None),
        })
        .setup(move |app| {
            // Poll /health in the background so the window shows immediately while the model
            // loads. With no local server, treat the (external) endpoint as already ready.
            tauri::async_runtime::spawn(async move {
                let ready = if is_local {
                    agent_runtime::wait_until_ready(&endpoint_setup, Duration::from_secs(300)).await
                } else {
                    true
                };
                ready_setup.store(ready, Ordering::Relaxed);
            });
            // Connect MCP servers (baostock 等) in the background; store into state when ready.
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let conns = connect_mcp_servers().await;
                if !conns.is_empty() {
                    *handle.state::<AppState>().mcp.lock().await = conns;
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            chat,
            start_task,
            approve,
            deny,
            cancel,
            list_components,
            list_providers,
            list_mcp,
            model_status,
            set_thinking,
            env_status,
            test_pg,
            approve_plan,
            reject_plan
        ])
        .run(tauri::generate_context!())
        .expect("failed to launch the desktop agent");
}
