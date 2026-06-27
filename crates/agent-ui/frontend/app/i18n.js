// 极简 i18n:多国语言文案表 + 运行时切换。文案只用文本插值,不拼 HTML。
// zh / en 全量;其余语言覆盖核心可见文案,缺失项回退英文(见 t())。
const STRINGS = {
  zh: {
    chat: "对话", workflow: "工作流", collab: "协作", skills: "技能", mcp: "MCP", settings: "设置",
    new_session: "新会话", recents: "最近", current_session: "当前会话", recents_hint: "多会话历史即将推出",
    canvas: "画布", monitor: "运行监控", results: "运行结果", auto_route_hint: "大/结构化输入自动分段",
    run: "运行任务", send: "发送", thinking: "思考中…", approve: "批准", deny: "拒绝",
    no_approval: "暂无待审批", chat_placeholder: "问点什么…(直接和模型对话)",
    placeholder: "描述一个交给智能体的任务…", ready: "就绪", running: "运行中…",
    await_approval: "等待审批", status: "状态", task: "任务", answer: "回答", error: "错误",
    cancelled: "已取消", coming: "即将推出",
    plan_mode: "计划模式", plan_title: "建议的计划", approve_plan: "批准执行", reject_plan: "拒绝", reject_reason: "说说哪里要改…",
    deep_mode: "深度任务", deep_planning: "正在分解任务…", deep_assembling: "正在汇总报告…",
    mcp_servers: "MCP 服务器", mcp_tools: "个工具", mcp_empty: "暂无已配置的 MCP 服务器", mcp_connecting: "连接中…", mcp_disabled: "已禁用",
    set_model: "本地模型", set_status: "状态",
    set_thinking_label: "思考模式", set_thinking_on: "开(显示推理)", set_thinking_off: "关(更快)",
    set_thinking_hint: "开:模型先推理(下方滚动显示思考)再答,质量更稳;关:跳过推理,响应更快、更省。",
    set_pg_title: "PG 量化库连接", set_pg_ok: "已检测到 PG_PASSWORD",
    set_pg_missing: "未检测到 PG_PASSWORD(查询会失败)", set_copy: "复制", set_copied: "已复制", set_recheck: "重新检测",
    set_pg_note: "出于安全,密码不在此输入——agent 绝不经手你的数据库密码。请在系统环境变量里设置,agent 只读取。",
    set_pg_step1: "① 在 cmd/PowerShell 运行:", set_pg_step2: "② 完全关闭并重新打开本程序(setx 只对新进程生效)",
    set_pg_step3: "③ 回到「🔌 MCP」页确认 mcp:pg 已连,或在对话里问\"用 pg_tables 列表\"",
    set_pg_file: "或者用文件(免环境变量,libpq 自动读):新建 %APPDATA%\\postgresql\\pgpass.conf,写一行 localhost:5432:eastmoney:postgres:你的密码 —— 同样不经过 agent。",
    set_test: "测试 PG 连接", set_testing: "测试中…", set_pg_connected: "✓ 连接成功,能查到数据", set_pg_failed: "✗ 连接失败:",
  },
  en: {
    chat: "Chat", workflow: "Workflow", collab: "Collab", skills: "Skills", mcp: "MCP", settings: "Settings",
    new_session: "New session", recents: "Recents", current_session: "Current session", recents_hint: "Multi-session history coming soon",
    canvas: "Canvas", monitor: "Run monitor", results: "Results", auto_route_hint: "Large/structured input is auto-split",
    run: "Run task", send: "Send", thinking: "Thinking…", approve: "Approve", deny: "Deny",
    no_approval: "No pending approval", chat_placeholder: "Ask anything… (chat directly with the model)",
    placeholder: "Describe a task for the agent…", ready: "Ready", running: "Running…",
    await_approval: "Awaiting approval", status: "Status", task: "Task", answer: "Answer", error: "Error",
    cancelled: "Cancelled", coming: "Coming soon",
    plan_mode: "Plan mode", plan_title: "Proposed plan", approve_plan: "Approve", reject_plan: "Reject", reject_reason: "What should change…",
    deep_mode: "Deep task", deep_planning: "Decomposing…", deep_assembling: "Assembling…",
    mcp_servers: "MCP servers", mcp_tools: "tools", mcp_empty: "No configured MCP servers", mcp_connecting: "Connecting…", mcp_disabled: "Disabled",
    set_model: "Local model", set_status: "Status",
    set_thinking_label: "Thinking", set_thinking_on: "On (show reasoning)", set_thinking_off: "Off (faster)",
    set_thinking_hint: "On: the model reasons first (live scroll below) then answers — steadier quality. Off: skips reasoning — faster, cheaper.",
    set_pg_title: "PG quant DB connection", set_pg_ok: "PG_PASSWORD detected",
    set_pg_missing: "PG_PASSWORD not set (queries will fail)", set_copy: "Copy", set_copied: "Copied", set_recheck: "Re-check",
    set_pg_note: "For safety the password is not entered here — the agent never handles your DB password. Set it as an OS environment variable; the agent only reads it.",
    set_pg_step1: "① Run in cmd/PowerShell:", set_pg_step2: "② Fully close and reopen this app (setx only affects new processes)",
    set_pg_step3: "③ Check 🔌 MCP for mcp:pg connected, or ask 'list tables with pg_tables' in chat",
    set_pg_file: "Or use a file (no env var; libpq reads it automatically): create %APPDATA%\\postgresql\\pgpass.conf with a line localhost:5432:eastmoney:postgres:your_password — also never through the agent.",
    set_test: "Test PG connection", set_testing: "Testing…", set_pg_connected: "✓ Connected — data reachable", set_pg_failed: "✗ Connection failed:",
  },
  ja: {
    chat: "チャット", workflow: "ワークフロー", collab: "コラボ", skills: "スキル", mcp: "MCP", settings: "設定",
    new_session: "新規セッション", recents: "最近", current_session: "現在のセッション", recents_hint: "複数セッション履歴は近日公開",
    send: "送信", thinking: "考え中…", ready: "準備完了", coming: "近日公開",
    chat_placeholder: "何でも聞いてください…(モデルと直接対話)",
    plan_mode: "プランモード", deep_mode: "ディープタスク",
    plan_title: "提案されたプラン", approve_plan: "承認して実行", reject_plan: "却下", reject_reason: "どこを直す?",
    deep_planning: "タスクを分解中…", deep_assembling: "レポートをまとめ中…", status: "状態", error: "エラー",
  },
  ko: {
    chat: "채팅", workflow: "워크플로", collab: "협업", skills: "스킬", mcp: "MCP", settings: "설정",
    new_session: "새 세션", recents: "최근", current_session: "현재 세션", recents_hint: "다중 세션 기록 곧 제공",
    send: "보내기", thinking: "생각 중…", ready: "준비됨", coming: "곧 제공",
    chat_placeholder: "무엇이든 물어보세요… (모델과 직접 대화)",
    plan_mode: "계획 모드", deep_mode: "심층 작업",
    plan_title: "제안된 계획", approve_plan: "승인 실행", reject_plan: "거부", reject_reason: "어디를 고칠까요?",
    deep_planning: "작업 분해 중…", deep_assembling: "보고서 정리 중…", status: "상태", error: "오류",
  },
  es: {
    chat: "Chat", workflow: "Flujo", collab: "Colaborar", skills: "Habilidades", mcp: "MCP", settings: "Ajustes",
    new_session: "Nueva sesión", recents: "Recientes", current_session: "Sesión actual", recents_hint: "Historial multisesión próximamente",
    send: "Enviar", thinking: "Pensando…", ready: "Listo", coming: "Próximamente",
    chat_placeholder: "Pregunta lo que sea… (habla directamente con el modelo)",
    plan_mode: "Modo plan", deep_mode: "Tarea profunda",
    plan_title: "Plan propuesto", approve_plan: "Aprobar", reject_plan: "Rechazar", reject_reason: "¿Qué cambiar?",
    deep_planning: "Descomponiendo…", deep_assembling: "Ensamblando…", status: "Estado", error: "Error",
  },
  fr: {
    chat: "Discussion", workflow: "Flux", collab: "Collab", skills: "Compétences", mcp: "MCP", settings: "Paramètres",
    new_session: "Nouvelle session", recents: "Récents", current_session: "Session actuelle", recents_hint: "Historique multisession bientôt",
    send: "Envoyer", thinking: "Réflexion…", ready: "Prêt", coming: "Bientôt",
    chat_placeholder: "Posez n'importe quelle question… (parlez directement au modèle)",
    plan_mode: "Mode plan", deep_mode: "Tâche approfondie",
    plan_title: "Plan proposé", approve_plan: "Approuver", reject_plan: "Rejeter", reject_reason: "Que changer ?",
    deep_planning: "Décomposition…", deep_assembling: "Assemblage…", status: "État", error: "Erreur",
  },
  de: {
    chat: "Chat", workflow: "Workflow", collab: "Zusammenarbeit", skills: "Fähigkeiten", mcp: "MCP", settings: "Einstellungen",
    new_session: "Neue Sitzung", recents: "Zuletzt", current_session: "Aktuelle Sitzung", recents_hint: "Multi-Sitzungsverlauf folgt bald",
    send: "Senden", thinking: "Denkt nach…", ready: "Bereit", coming: "Demnächst",
    chat_placeholder: "Frag irgendetwas… (direkt mit dem Modell chatten)",
    plan_mode: "Planmodus", deep_mode: "Tiefe Aufgabe",
    plan_title: "Vorgeschlagener Plan", approve_plan: "Genehmigen", reject_plan: "Ablehnen", reject_reason: "Was ändern?",
    deep_planning: "Zerlege Aufgabe…", deep_assembling: "Stelle Bericht zusammen…", status: "Status", error: "Fehler",
  },
  ru: {
    chat: "Чат", workflow: "Процесс", collab: "Совместно", skills: "Навыки", mcp: "MCP", settings: "Настройки",
    new_session: "Новая сессия", recents: "Недавние", current_session: "Текущая сессия", recents_hint: "История нескольких сессий скоро",
    send: "Отправить", thinking: "Думаю…", ready: "Готово", coming: "Скоро",
    chat_placeholder: "Спросите что угодно… (общение напрямую с моделью)",
    plan_mode: "Режим плана", deep_mode: "Глубокая задача",
    plan_title: "Предложенный план", approve_plan: "Утвердить", reject_plan: "Отклонить", reject_reason: "Что изменить?",
    deep_planning: "Разбиваю задачу…", deep_assembling: "Собираю отчёт…", status: "Статус", error: "Ошибка",
  },
};

// 选择器用:[code, 母语名]。
export const LANGS = [
  ["zh", "简体中文"],
  ["en", "English"],
  ["ja", "日本語"],
  ["ko", "한국어"],
  ["es", "Español"],
  ["fr", "Français"],
  ["de", "Deutsch"],
  ["ru", "Русский"],
];

let lang = "zh";
// 选中语言 → 缺失则回退英文 → 再回退 key 本身(永不显示空)。
export function t(key) {
  return (STRINGS[lang] && STRINGS[lang][key]) || (STRINGS.en && STRINGS.en[key]) || key;
}
export function setLang(next) {
  if (STRINGS[next]) lang = next;
}
export function getLang() {
  return lang;
}
