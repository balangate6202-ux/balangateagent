// Frontend logic. The WebView has no system access; it only invokes Tauri commands
// (start_task / approve / deny / cancel) and renders streamed `server-event` payloads,
// which carry the same shapes as the agent-runtime ServerEvent contract.
//
// All rendering uses textContent / DOM nodes (never innerHTML), so model-controlled
// strings (tool names, reasons, results) cannot inject markup.

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const taskInput = document.getElementById("task-input");
const runBtn = document.getElementById("run-btn");
const history = document.getElementById("task-history");
const log = document.getElementById("log");
const approval = document.getElementById("approval");
const approveBtn = document.getElementById("approve-btn");
const denyBtn = document.getElementById("deny-btn");
const status = document.getElementById("status");

function el(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function clear(node) {
  while (node.firstChild) node.removeChild(node.firstChild);
}

function addEntry(kind, tag, text) {
  const entry = el("div", `entry ${kind}`);
  entry.appendChild(el("span", "tag", tag));
  entry.appendChild(el("span", "body", text));
  log.appendChild(entry);
  log.scrollTop = log.scrollHeight;
}

// The assistant's answer streams in token by token; accumulate it into a single
// growing "回答" bubble rather than one entry per fragment.
let streamEntry = null;
function appendToken(text) {
  if (!streamEntry) {
    streamEntry = el("div", "entry result");
    streamEntry.appendChild(el("span", "tag", "回答"));
    streamEntry.body = el("span", "body", "");
    streamEntry.appendChild(streamEntry.body);
    log.appendChild(streamEntry);
  }
  streamEntry.body.textContent += text;
  log.scrollTop = log.scrollHeight;
}
function endStream(suffix) {
  if (streamEntry) {
    if (suffix) streamEntry.body.textContent += suffix;
    streamEntry = null;
  }
}

function setApproval(card) {
  clear(approval);
  if (!card) {
    approval.className = "approval empty";
    approval.appendChild(document.createTextNode("No pending approval."));
    approveBtn.disabled = true;
    denyBtn.disabled = true;
    return;
  }
  approval.className = "approval";

  const head = el("div");
  head.appendChild(el("b", null, `${card.tool}.${card.action}`));
  head.appendChild(document.createTextNode(" · "));
  head.appendChild(el("span", "risk", String(card.risk)));
  approval.appendChild(head);

  approval.appendChild(el("div", null, (card.reasons || []).join("; ")));
  approval.appendChild(el("pre", null, JSON.stringify(card.parameters, null, 2)));

  approveBtn.disabled = false;
  denyBtn.disabled = false;
}

function handleEvent(ev) {
  switch (ev.type) {
    case "token":
      appendToken(ev.text);
      break;
    case "tool_status": {
      const kind = ev.decision.startsWith("executed")
        ? "executed"
        : ev.decision === "denied"
          ? "denied"
          : "tool";
      const detail = ev.detail ? ` — ${ev.detail}` : "";
      addEntry(kind, `${ev.tool}.${ev.action}`, `${ev.decision}${detail}`);
      break;
    }
    case "approval_request":
      addEntry("tool", "审批", `${ev.card.tool}.${ev.card.action} 需要审批`);
      setApproval(ev.card);
      status.textContent = "等待审批";
      break;
    case "result": {
      const evidence = (ev.evidence && ev.evidence.length)
        ? `  ·  证据:${ev.evidence.join(", ")}`
        : "  ·  证据:无(只读)";
      // If the answer was streamed, just append the evidence note to that bubble;
      // otherwise (e.g. a tool-only turn) render the response as a fresh entry.
      if (streamEntry) endStream(evidence);
      else addEntry("result", "回答", `${ev.response}${evidence}`);
      setApproval(null);
      status.textContent = "内核就绪 · 模型受控";
      runBtn.disabled = false;
      break;
    }
    case "error":
      endStream();
      addEntry("error", "错误", ev.message);
      setApproval(null);
      status.textContent = "内核就绪 · 模型受控";
      runBtn.disabled = false;
      break;
    case "cancelled":
      endStream();
      addEntry("error", "已取消", "任务已取消");
      setApproval(null);
      runBtn.disabled = false;
      break;
    default:
      addEntry("tool", ev.type, JSON.stringify(ev));
  }
}

listen("server-event", (event) => handleEvent(event.payload));

runBtn.addEventListener("click", async () => {
  const task = taskInput.value.trim();
  if (!task) return;
  streamEntry = null;
  history.prepend(el("li", null, task));
  addEntry("tool", "任务", task);
  runBtn.disabled = true;
  status.textContent = "运行中…";
  try {
    await invoke("start_task", { task });
  } catch (e) {
    addEntry("error", "错误", String(e));
    runBtn.disabled = false;
  }
});

approveBtn.addEventListener("click", async () => {
  setApproval(null);
  status.textContent = "运行中…";
  try {
    await invoke("approve");
  } catch (e) {
    addEntry("error", "错误", String(e));
  }
});

denyBtn.addEventListener("click", async () => {
  setApproval(null);
  status.textContent = "运行中…";
  try {
    await invoke("deny", { reason: "rejected by user" });
  } catch (e) {
    addEntry("error", "错误", String(e));
  }
});
