// 应用壳:左【图标活动栏】(非工作面:协作/技能/MCP/设置) + 【会话面板】 + 主区【顶部 tab 栏】
// (工作面:对话/画布/运行监控/运行结果)。单一 view 状态,tab 与图标各高亮自己那半。
// 文本只走插值,绝不 innerHTML。
import { html, render, useState } from "../vendor/preact-htm.standalone.js";
import { t, setLang, getLang, LANGS } from "./i18n.js";
import { ChatView } from "./chat.js";
import { McpView } from "./mcp.js";
import { SettingsView } from "./settings.js";

// 主区顶部工作面 tab(IDE 编辑器标签风)
const TABS = [
  ["chat", "💬"],
  ["canvas", "🎨"],
  ["monitor", "📈"],
  ["results", "📄"],
];
// 左侧图标活动栏:非工作面的辅助区
const RAIL = [
  ["collab", "👥"],
  ["skills", "🧩"],
  ["mcp", "🔌"],
  ["settings", "⚙️"],
];

function App() {
  const [view, setView] = useState("chat");
  const [, force] = useState(0); // 语言切换后强制重渲染
  const [newSeq, setNewSeq] = useState(0); // "新会话" → ChatView 重挂载清空

  const body =
    view === "chat"
      ? html`<${ChatView} key=${newSeq} />`
      : view === "mcp"
        ? html`<${McpView} />`
        : view === "settings"
          ? html`<${SettingsView} />`
          : html`<div class="placeholder-view">${t(view)} · ${t("coming")}</div>`;

  return html`
    <div class="shell">
      <nav class="rail">
        ${RAIL.map(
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
      </nav>

      <aside class="session-panel">
        <div class="brand">
          <span class="brand-dot"></span>
          <span class="brand-name">桌面智能体</span>
        </div>
        <button
          class="new-session"
          onClick=${() => {
            setView("chat");
            setNewSeq((n) => n + 1);
          }}
        >
          <span class="ns-plus">＋</span> ${t("new_session")}
        </button>
        <div class="recents">
          <div class="recents-head">${t("recents")}</div>
          <div class="recents-item active">
            <span class="rec-ico">💬</span>
            <span class="rec-title">${t("current_session")}</span>
          </div>
          <div class="recents-hint">${t("recents_hint")}</div>
        </div>

        <div class="side-foot">
          <span class="lang-globe">🌐</span>
          <select
            class="lang-select"
            value=${getLang()}
            onChange=${(e) => {
              setLang(e.target.value);
              force((n) => n + 1);
            }}
          >
            ${LANGS.map(([code, name]) => html`<option value=${code}>${name}</option>`)}
          </select>
        </div>
      </aside>

      <main class="content">
        <div class="tabbar">
          ${TABS.map(
            ([id, icon]) => html`
              <button
                class=${"tab" + (view === id ? " active" : "")}
                onClick=${() => setView(id)}
              >
                <span class="tab-ico">${icon}</span><span class="tab-label">${t(id)}</span>
              </button>
            `,
          )}
        </div>
        <div class="tab-body">${body}</div>
      </main>
    </div>
  `;
}

render(html`<${App} />`, document.getElementById("app"));
