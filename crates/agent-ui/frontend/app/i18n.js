// 极简 i18n:中/英文案表 + 运行时切换。文案只用文本插值,不拼 HTML。
const STRINGS = {
  zh: {
    chat: "对话", workflow: "工作流", collab: "协作", skills: "技能", mcp: "MCP", settings: "设置",
    run: "运行任务", approve: "批准", deny: "拒绝", no_approval: "暂无待审批",
    placeholder: "描述一个交给智能体的任务…", ready: "内核就绪 · 模型受控", running: "运行中…",
    await_approval: "等待审批", status: "状态", task: "任务", answer: "回答", error: "错误",
    cancelled: "已取消", coming: "即将推出",
  },
  en: {
    chat: "Chat", workflow: "Workflow", collab: "Collab", skills: "Skills", mcp: "MCP", settings: "Settings",
    run: "Run task", approve: "Approve", deny: "Deny", no_approval: "No pending approval",
    placeholder: "Describe a task for the agent…", ready: "Kernel ready · model gated", running: "Running…",
    await_approval: "Awaiting approval", status: "Status", task: "Task", answer: "Answer", error: "Error",
    cancelled: "Cancelled", coming: "Coming soon",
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
