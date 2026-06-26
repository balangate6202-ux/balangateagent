// 应用壳:左侧图标导航 + 内容区 + 中/英切换。批次 1 只接通"对话"视图;工作流/协作/
// 技能/MCP/设置先占位(批次 2 接入画布与设置)。
import { html, render, useState } from "../vendor/preact-htm.standalone.js";
import { t, setLang, getLang } from "./i18n.js";
import { ChatView } from "./chat.js";
import { McpView } from "./mcp.js";
import { SettingsView } from "./settings.js";

const NAV = [
  ["chat", "💬"],
  ["workflow", "🔧"],
  ["collab", "👥"],
  ["skills", "🧩"],
  ["mcp", "🔌"],
  ["settings", "⚙️"],
];

function App() {
  const [view, setView] = useState("chat");
  const [, force] = useState(0); // 语言切换后强制重渲染

  const body =
    view === "chat"
      ? html`<${ChatView} />`
      : view === "mcp"
        ? html`<${McpView} />`
        : view === "settings"
          ? html`<${SettingsView} />`
          : html`<div class="placeholder-view">${t(view)} · ${t("coming")}</div>`;

  return html`
    <div class="shell">
      <nav class="rail">
        ${NAV.map(
          ([id, icon]) => html`
            <button
              class=${"rail-btn" + (view === id ? " active" : "")}
              title=${t(id)}
              onClick=${() => setView(id)}
            >
              ${icon}
            </button>
          `,
        )}
        <button
          class="rail-btn lang"
          title="中 / EN"
          onClick=${() => {
            setLang(getLang() === "zh" ? "en" : "zh");
            force((n) => n + 1);
          }}
        >
          文/A
        </button>
      </nav>
      <main class="content">${body}</main>
    </div>
  `;
}

render(html`<${App} />`, document.getElementById("app"));
