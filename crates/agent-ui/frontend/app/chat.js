// 对话视图:纯一问一答,直连模型(`chat` 命令做一次补全,无工具循环、无审批)。
// 工具循环 / 节点图 / 审批属于「工作流」视图。文本只走插值(默认转义),绝不 innerHTML。
import { html, useState, useEffect, useRef } from "../vendor/preact-htm.standalone.js";
import { t } from "./i18n.js";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

let seq = 0;
const uid = () => `m${seq++}`;

export function ChatView() {
  const [log, setLog] = useState([]); // { id, role: user|assistant|error|plan, body?, plan?, todos? }
  const [model, setModel] = useState("");
  const [busy, setBusy] = useState(false);
  const [text, setText] = useState("");
  const [steps, setSteps] = useState(null);
  const [thinking, setThinking] = useState(""); // live reasoning preview (Codex-style)
  const logRef = useRef(null);
  const thinkRef = useRef(null);
  const streamRef = useRef(null); // id of the assistant bubble being streamed into, or null

  // Live answer streaming: append each `chat-token` to the current assistant bubble (created
  // lazily on the first token). Only the answer streams — reasoning is filtered server-side.
  useEffect(() => {
    let unlisten;
    listen("chat-token", (event) => {
      const piece = (event.payload && event.payload.text) || "";
      if (!piece) return;
      setLog((l) => {
        if (streamRef.current == null) {
          const id = uid();
          streamRef.current = id;
          return [...l, { id, role: "assistant", body: piece }];
        }
        return l.map((m) =>
          m.id === streamRef.current ? { ...m, body: (m.body || "") + piece } : m,
        );
      });
    }).then((fn) => {
      unlisten = fn;
    });
    return () => {
      if (unlisten) unlisten();
    };
  }, []);

  // Live reasoning stream (Codex-style): append each `chat-thinking` fragment to a compact
  // scrolling preview. Capped so a long chain-of-thought can't grow unbounded.
  useEffect(() => {
    let un;
    listen("chat-thinking", (e) => {
      const piece = (e.payload && e.payload.text) || "";
      if (piece) setThinking((s) => (s + piece).slice(-4000));
    }).then((fn) => (un = fn));
    return () => un && un();
  }, []);

  // Auto-scroll the thinking preview to its latest line.
  useEffect(() => {
    if (thinkRef.current) thinkRef.current.scrollTop = thinkRef.current.scrollHeight;
  }, [thinking]);

  // Live step events for deep-mode task decomposition progress.
  useEffect(() => {
    let un;
    listen("chat-step", (e) => {
      const p = e.payload || {};
      if (p.phase === "plan") setSteps((p.titles || []).map((title) => ({ title, status: "pending" })));
      else if (p.phase === "run") setSteps((s) => (s || []).map((it, i) => (i === p.index ? { ...it, status: "running" } : it)));
      else if (p.phase === "done") setSteps((s) => (s || []).map((it, i) => (i === p.index ? { ...it, status: "completed" } : it)));
    }).then((fn) => (un = fn));
    return () => un && un();
  }, []);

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
  }, [log, busy, thinking, steps]);

  // Reconcile the final result with whatever streamed: a plan replaces the (empty) stream
  // bubble with a card; text finalizes the streamed bubble (or appends one if nothing streamed).
  function finalizeReply(reply) {
    setThinking(""); // answer arrived → collapse the thinking preview
    if (reply && reply.kind === "plan") {
      setLog((l) => {
        const cleaned = l.filter((m) => !(m.id === streamRef.current && !m.body));
        return [...cleaned, { id: uid(), role: "plan", plan: reply.plan, todos: reply.todos || [] }];
      });
      streamRef.current = null;
      return;
    }
    const finalText = (reply && reply.text) || "";
    setLog((l) => {
      if (streamRef.current != null) {
        return l.map((m) =>
          m.id === streamRef.current ? { ...m, body: finalText || m.body || "(空回复)" } : m,
        );
      }
      return [...l, { id: uid(), role: "assistant", body: finalText || "(空回复)" }];
    });
    streamRef.current = null;
  }

  async function send() {
    const message = text.trim();
    if (!message || busy) return;
    setSteps(null);
    setThinking("");
    setLog((l) => [...l, { id: uid(), role: "user", body: message }]);
    setText("");
    setBusy(true);
    streamRef.current = null;
    try {
      finalizeReply(await invoke("chat", { message }));
    } catch (error) {
      streamRef.current = null;
      setLog((l) => [...l, { id: uid(), role: "error", body: String(error) }]);
    } finally {
      setBusy(false);
    }
  }

  async function decide(approved, reason) {
    setBusy(true);
    streamRef.current = null;
    try {
      finalizeReply(
        approved ? await invoke("approve_plan") : await invoke("reject_plan", { reason: reason || "" }),
      );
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
      <div class="log" ref=${logRef}>
        ${log.length === 0
          ? html`<div class="chat-empty">
              <div class="empty-title">${t("chat")}</div>
              <div class="empty-sub">${t("chat_placeholder")}</div>
            </div>`
          : ""}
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
        ${steps
          ? html`<ul class="deep-steps">
              ${steps.map((s, i) => html`<li class=${"deep-step " + s.status} key=${i}>
                <span class="dot"></span>${s.title}
              </li>`)}
            </ul>`
          : ""}
        ${busy && thinking
          ? html`<div class="thinking">
              <div class="thinking-head"><span class="think-dot"></span>${t("thinking")}</div>
              <div class="thinking-body" ref=${thinkRef}>${thinking}</div>
            </div>`
          : ""}
      </div>
      <div class="composer-wrap">
        <div class="composer">
          <textarea
            rows="1"
            placeholder=${t("chat_placeholder")}
            value=${text}
            onInput=${(e) => setText(e.target.value)}
            onKeyDown=${onKey}
          ></textarea>
          <div class="composer-foot">
            <span class="auto-hint">${t("auto_route_hint")}</span>
            <div class="composer-right">
              ${model ? html`<span class="model-tag">${model}</span>` : ""}
              <button class="send-btn" disabled=${busy || !text.trim()} onClick=${send} title=${t("send")}>
                ${busy ? "…" : "↑"}
              </button>
            </div>
          </div>
        </div>
        <div class="composer-status">${busy ? t("thinking") : t("ready")}</div>
      </div>
    </div>
  `;
}
