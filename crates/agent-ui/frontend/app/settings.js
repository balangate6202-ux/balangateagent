// 设置视图:模型信息 + 数据源凭证指引。
// 安全:**不在这里输入密码**。数据库密码由用户在系统环境变量设置,agent 只读不存
// (密码绝不经过 app)。这里只显示状态 + 给出可复制的命令 + 引导。文本只走插值,绝不 innerHTML。
import { html, useState, useEffect } from "../vendor/preact-htm.standalone.js";
import { t } from "./i18n.js";

const { invoke } = window.__TAURI__.core;

export function SettingsView() {
  const [model, setModel] = useState("");
  const [thinking, setThinking] = useState(true);
  const [pgSet, setPgSet] = useState(null); // null=加载中
  const [copied, setCopied] = useState(false);
  const [testing, setTesting] = useState(false);
  const [test, setTest] = useState(null); // { ok, detail } | null

  const refresh = () => {
    invoke("model_status")
      .then((s) => {
        setModel(s.label);
        setThinking(!!s.thinking);
      })
      .catch(() => {});
    invoke("env_status").then((s) => setPgSet(!!s.pg_password_set)).catch(() => setPgSet(false));
  };
  useEffect(refresh, []);

  function toggleThinking() {
    const next = !thinking;
    invoke("set_thinking", { on: next }).then(() => setThinking(next)).catch(() => {});
  }

  // Real connectivity test through mcp:pg (works for env var OR pgpass file).
  function testPg() {
    setTesting(true);
    setTest(null);
    invoke("test_pg")
      .then((r) => setTest(r))
      .catch((e) => setTest({ ok: false, detail: String(e) }))
      .finally(() => {
        setTesting(false);
        refresh();
      });
  }

  const cmd = 'setx PG_PASSWORD "你的PG密码"';
  function copyCmd() {
    navigator.clipboard.writeText(cmd).then(() => {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    });
  }

  return html`
    <div class="settings-view">
      <h2 class="settings-title">${t("settings")}</h2>

      <div class="settings-card">
        <div class="settings-row"><span class="settings-key">${t("set_model")}</span><span>${model || "—"}</span></div>
        <div class="settings-row">
          <span class="settings-key">${t("set_thinking_label")}</span>
          <label class="chip ${thinking ? "on" : ""}" onClick=${toggleThinking}>
            <input type="checkbox" checked=${thinking} onChange=${toggleThinking} />
            ${thinking ? t("set_thinking_on") : t("set_thinking_off")}
          </label>
        </div>
        <p class="settings-note">${t("set_thinking_hint")}</p>
      </div>

      <div class="settings-card">
        <div class="settings-card-head">${t("set_pg_title")}</div>
        <div class="settings-row">
          <span class="settings-key">${t("set_status")}</span>
          ${pgSet === null
            ? html`<span class="settings-muted">…</span>`
            : pgSet
              ? html`<span class="settings-ok">● ${t("set_pg_ok")}</span>`
              : html`<span class="settings-bad">● ${t("set_pg_missing")}</span>`}
        </div>
        <p class="settings-note">${t("set_pg_note")}</p>
        <ol class="settings-steps">
          <li>${t("set_pg_step1")}<code class="settings-cmd">${cmd}</code>
            <button class="settings-copy" onClick=${copyCmd}>${copied ? t("set_copied") : t("set_copy")}</button>
          </li>
          <li>${t("set_pg_step2")}</li>
          <li>${t("set_pg_step3")}</li>
        </ol>
        <p class="settings-note">${t("set_pg_file")}</p>
        <button class="settings-refresh" disabled=${testing} onClick=${testPg}>
          ${testing ? t("set_testing") : t("set_test")}
        </button>
        ${test
          ? html`<div class=${"settings-test " + (test.ok ? "ok" : "bad")}>
              ${test.ok ? t("set_pg_connected") : t("set_pg_failed")}
              ${test.detail ? html`<pre>${String(test.detail).slice(0, 400)}</pre>` : ""}
            </div>`
          : ""}
      </div>
    </div>
  `;
}
