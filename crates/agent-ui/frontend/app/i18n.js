// 极简 i18n:中/英文案表 + 运行时切换。文案只用文本插值,不拼 HTML。
const STRINGS = {
  zh: {
    chat: "对话", workflow: "工作流", collab: "协作", skills: "技能", mcp: "MCP", settings: "设置",
    run: "运行任务", send: "发送", thinking: "思考中…", approve: "批准", deny: "拒绝",
    no_approval: "暂无待审批", chat_placeholder: "问点什么…(直接和模型对话)",
    placeholder: "描述一个交给智能体的任务…", ready: "就绪", running: "运行中…",
    await_approval: "等待审批", status: "状态", task: "任务", answer: "回答", error: "错误",
    cancelled: "已取消", coming: "即将推出",
    plan_mode: "计划模式", plan_title: "建议的计划", approve_plan: "批准执行", reject_plan: "拒绝", reject_reason: "说说哪里要改…",
    deep_mode: "深度任务", deep_planning: "正在分解任务…", deep_assembling: "正在汇总报告…",
    mcp_servers: "MCP 服务器", mcp_tools: "个工具", mcp_empty: "暂无已配置的 MCP 服务器", mcp_connecting: "连接中…", mcp_disabled: "已禁用",
    set_model: "本地模型", set_status: "状态", set_pg_title: "PG 量化库连接", set_pg_ok: "已检测到 PG_PASSWORD",
    set_pg_missing: "未检测到 PG_PASSWORD(查询会失败)", set_copy: "复制", set_copied: "已复制", set_recheck: "重新检测",
    set_pg_note: "出于安全,密码不在此输入——agent 绝不经手你的数据库密码。请在系统环境变量里设置,agent 只读取。",
    set_pg_step1: "① 在 cmd/PowerShell 运行:", set_pg_step2: "② 完全关闭并重新打开本程序(setx 只对新进程生效)",
    set_pg_step3: "③ 回到「🔌 MCP」页确认 mcp:pg 已连,或在对话里问\"用 pg_tables 列表\"",
    set_pg_file: "或者用文件(免环境变量,libpq 自动读):新建 %APPDATA%\\postgresql\\pgpass.conf,写一行 localhost:5432:eastmoney:postgres:你的密码 —— 同样不经过 agent。",
    set_test: "测试 PG 连接", set_testing: "测试中…", set_pg_connected: "✓ 连接成功,能查到数据", set_pg_failed: "✗ 连接失败:",
  },
  en: {
    chat: "Chat", workflow: "Workflow", collab: "Collab", skills: "Skills", mcp: "MCP", settings: "Settings",
    run: "Run task", send: "Send", thinking: "Thinking…", approve: "Approve", deny: "Deny",
    no_approval: "No pending approval", chat_placeholder: "Ask anything… (chat directly with the model)",
    placeholder: "Describe a task for the agent…", ready: "Ready", running: "Running…",
    await_approval: "Awaiting approval", status: "Status", task: "Task", answer: "Answer", error: "Error",
    cancelled: "Cancelled", coming: "Coming soon",
    plan_mode: "Plan mode", plan_title: "Proposed plan", approve_plan: "Approve", reject_plan: "Reject", reject_reason: "What should change…",
    deep_mode: "Deep task", deep_planning: "Decomposing…", deep_assembling: "Assembling…",
    mcp_servers: "MCP servers", mcp_tools: "tools", mcp_empty: "No configured MCP servers", mcp_connecting: "Connecting…", mcp_disabled: "Disabled",
    set_model: "Local model", set_status: "Status", set_pg_title: "PG quant DB connection", set_pg_ok: "PG_PASSWORD detected",
    set_pg_missing: "PG_PASSWORD not set (queries will fail)", set_copy: "Copy", set_copied: "Copied", set_recheck: "Re-check",
    set_pg_note: "For safety the password is not entered here — the agent never handles your DB password. Set it as an OS environment variable; the agent only reads it.",
    set_pg_step1: "① Run in cmd/PowerShell:", set_pg_step2: "② Fully close and reopen this app (setx only affects new processes)",
    set_pg_step3: "③ Check 🔌 MCP for mcp:pg connected, or ask 'list tables with pg_tables' in chat",
    set_pg_file: "Or use a file (no env var; libpq reads it automatically): create %APPDATA%\\postgresql\\pgpass.conf with a line localhost:5432:eastmoney:postgres:your_password — also never through the agent.",
    set_test: "Test PG connection", set_testing: "Testing…", set_pg_connected: "✓ Connected — data reachable", set_pg_failed: "✗ Connection failed:",
  },
};

let lang = "zh";
export function t(key) {
  return (STRINGS[lang] && STRINGS[lang][key]) || key;
}
export function setLang(next) {
  lang = next;
}
export function getLang() {
  return lang;
}
