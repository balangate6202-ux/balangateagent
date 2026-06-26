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
    mcp_servers: "MCP 服务器", mcp_tools: "个工具", mcp_empty: "暂无已配置的 MCP 服务器", mcp_connecting: "连接中…", mcp_disabled: "已禁用",
  },
  en: {
    chat: "Chat", workflow: "Workflow", collab: "Collab", skills: "Skills", mcp: "MCP", settings: "Settings",
    run: "Run task", send: "Send", thinking: "Thinking…", approve: "Approve", deny: "Deny",
    no_approval: "No pending approval", chat_placeholder: "Ask anything… (chat directly with the model)",
    placeholder: "Describe a task for the agent…", ready: "Ready", running: "Running…",
    await_approval: "Awaiting approval", status: "Status", task: "Task", answer: "Answer", error: "Error",
    cancelled: "Cancelled", coming: "Coming soon",
    plan_mode: "Plan mode", plan_title: "Proposed plan", approve_plan: "Approve", reject_plan: "Reject", reject_reason: "What should change…",
    mcp_servers: "MCP servers", mcp_tools: "tools", mcp_empty: "No configured MCP servers", mcp_connecting: "Connecting…", mcp_disabled: "Disabled",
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
