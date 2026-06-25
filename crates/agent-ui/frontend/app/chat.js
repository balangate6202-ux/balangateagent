// 对话视图:IM 气泡 + token 流式 + 工具状态 + 内联审批卡。移植自旧 app.js,改为
// Preact 组件。所有文本走插值(默认转义),绝不 innerHTML;审批必须人点确认才执行。
import { html, useState, useEffect, useRef } from "../vendor/preact-htm.standalone.js";
import { t } from "./i18n.js";
import { ApprovalCard } from "./approval.js";

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

let seq = 0;
const uid = () => `e${seq++}`;

export function ChatView() {
  const [log, setLog] = useState([]);
  const [status, setStatus] = useState(t("ready"));
  const [card, setCard] = useState(null);
  const [running, setRunning] = useState(false);
  const [task, setTask] = useState("");
  const [model, setModel] = useState("");
  const streamId = useRef(null); // id of the growing "回答" bubble, or null
  const logRef = useRef(null);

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

  const add = (kind, tag, body) => setLog((l) => [...l, { id: uid(), kind, tag, body }]);

  const appendToken = (text) =>
    setLog((l) => {
      if (streamId.current) {
        return l.map((e) => (e.id === streamId.current ? { ...e, body: e.body + text } : e));
      }
      const id = uid();
      streamId.current = id;
      return [...l, { id, kind: "result", tag: t("answer"), body: text }];
    });

  useEffect(() => {
    const unlisten = listen("server-event", (event) => {
      const m = event.payload;
      switch (m.type) {
        case "token":
          appendToken(m.text);
          break;
        case "tool_status": {
          const kind = m.decision.startsWith("executed")
            ? "executed"
            : m.decision === "denied"
              ? "denied"
              : "tool";
          add(kind, `${m.tool}.${m.action}`, m.decision + (m.detail ? ` — ${m.detail}` : ""));
          break;
        }
        case "approval_request":
          setCard(m.card);
          setStatus(t("await_approval"));
          break;
        case "result": {
          const evidence =
            m.evidence && m.evidence.length
              ? `  ·  证据:${m.evidence.join(", ")}`
              : "  ·  证据:无(只读)";
          if (streamId.current) {
            const id = streamId.current;
            setLog((l) => l.map((e) => (e.id === id ? { ...e, body: e.body + evidence } : e)));
            streamId.current = null;
          } else {
            add("result", t("answer"), `${m.response}${evidence}`);
          }
          setCard(null);
          setStatus(t("ready"));
          setRunning(false);
          break;
        }
        case "error":
          streamId.current = null;
          add("error", t("error"), m.message);
          setCard(null);
          setStatus(t("ready"));
          setRunning(false);
          break;
        case "cancelled":
          streamId.current = null;
          add("error", t("cancelled"), t("cancelled"));
          setCard(null);
          setRunning(false);
          break;
      }
    });
    return () => {
      unlisten.then((off) => off());
    };
  }, []);

  useEffect(() => {
    if (logRef.current) logRef.current.scrollTop = logRef.current.scrollHeight;
  }, [log]);

  async function run() {
    const trimmed = task.trim();
    if (!trimmed) return;
    streamId.current = null;
    add("tool", t("task"), trimmed);
    setRunning(true);
    setStatus(t("running"));
    try {
      await invoke("start_task", { task: trimmed });
    } catch (error) {
      add("error", t("error"), String(error));
      setRunning(false);
    }
  }

  return html`
    <div class="chat">
      <div class="chat-top">
        ${t("status")}: ${status}${model ? html`　·　模型: ${model}` : ""}
      </div>
      <div class="log" ref=${logRef}>
        ${log.map(
          (e) => html`
            <div class=${"entry " + e.kind} key=${e.id}>
              <span class="tag">${e.tag}</span><span class="body">${e.body}</span>
            </div>
          `,
        )}
      </div>
      ${card && html`<${ApprovalCard} card=${card} />`}
      <div class="composer">
        <textarea
          rows="2"
          placeholder=${t("placeholder")}
          value=${task}
          onInput=${(e) => setTask(e.target.value)}
        ></textarea>
        <button disabled=${running} onClick=${run}>${t("run")}</button>
      </div>
    </div>
  `;
}
