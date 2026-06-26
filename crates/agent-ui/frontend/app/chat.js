// 对话视图:纯一问一答,直连模型(`chat` 命令做一次补全,无工具循环、无审批)。
// 工具循环 / 节点图 / 审批属于「工作流」视图。文本只走插值(默认转义),绝不 innerHTML。
import { html, useState, useEffect, useRef } from "../vendor/preact-htm.standalone.js";
import { t } from "./i18n.js";

const { invoke } = window.__TAURI__.core;

let seq = 0;
const uid = () => `m${seq++}`;

export function ChatView() {
  const [log, setLog] = useState([]); // { id, role: user|assistant|error|plan, body?, plan?, todos? }
  const [model, setModel] = useState("");
  const [busy, setBusy] = useState(false);
  const [text, setText] = useState("");
  const [planMode, setPlanMode] = useState(false);
  const logRef = useRef(null);

  // Poll model load/ready state for the header indicator.
  useEffect(() => {
    let timer;
    const poll = () =>
      invoke("model_status")
        .then((s) => {
          setModel(`${s.label}${s.ready ? "" : " · 加载中…"}`);
          if (!s.ready) timer = setTimeout(poll, 1500);
        })
        .catch(() => {});
    poll();
    return () => clearTimeout(timer);
  }, []);

  useEffect(() => {
    if (logRef.current) logRef.current.scrollTop = logRef.current.scrollHeight;
  }, [log, busy]);

  function appendReply(reply) {
    if (reply && reply.kind === "plan") {
      setLog((l) => [...l, { id: uid(), role: "plan", plan: reply.plan, todos: reply.todos || [] }]);
    } else {
      setLog((l) => [...l, { id: uid(), role: "assistant", body: (reply && reply.text) || "(空回复)" }]);
    }
  }

  async function send() {
    const message = text.trim();
    if (!message || busy) return;
    setLog((l) => [...l, { id: uid(), role: "user", body: message }]);
    setText("");
    setBusy(true);
    try {
      appendReply(await invoke("chat", { message, planMode }));
    } catch (error) {
      setLog((l) => [...l, { id: uid(), role: "error", body: String(error) }]);
    } finally {
      setBusy(false);
    }
  }

  async function decide(approved, reason) {
    setBusy(true);
    try {
      appendReply(approved ? await invoke("approve_plan") : await invoke("reject_plan", { reason: reason || "" }));
    } catch (error) {
      setLog((l) => [...l, { id: uid(), role: "error", body: String(error) }]);
    } finally {
      setBusy(false);
    }
  }

  function onKey(e) {
    // Enter 发送,Shift+Enter 换行。
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      send();
    }
  }

  return html`
    <div class="chat">
      <div class="chat-top">
        ${t("status")}: ${busy ? t("thinking") : t("ready")}${model ? html`　·　模型: ${model}` : ""}
        <label class="plan-toggle">
          <input type="checkbox" checked=${planMode} onChange=${(e) => setPlanMode(e.target.checked)} />
          ${t("plan_mode")}
        </label>
      </div>
      <div class="log" ref=${logRef}>
        ${log.map((m) =>
          m.role === "plan"
            ? html`
                <div class="plan-card" key=${m.id}>
                  <div class="plan-head">${t("plan_title")}</div>
                  <div class="plan-body">${m.plan}</div>
                  <ul class="todos">
                    ${(m.todos || []).map(
                      (td) => html`<li class=${"todo " + td.status} key=${td.id}>
                        <span class="dot"></span>${td.content}
                      </li>`,
                    )}
                  </ul>
                  <div class="plan-actions">
                    <button onClick=${() => decide(true)}>${t("approve_plan")}</button>
                    <button class="reject" onClick=${() => decide(false, prompt(t("reject_reason")) || "")}>
                      ${t("reject_plan")}
                    </button>
                  </div>
                </div>
              `
            : html`<div class=${"bubble " + m.role} key=${m.id}><span class="body">${m.body}</span></div>`,
        )}
      </div>
      <div class="composer">
        <textarea
          rows="2"
          placeholder=${t("chat_placeholder")}
          value=${text}
          onInput=${(e) => setText(e.target.value)}
          onKeyDown=${onKey}
        ></textarea>
        <button disabled=${busy} onClick=${send}>${t("send")}</button>
      </div>
    </div>
  `;
}
