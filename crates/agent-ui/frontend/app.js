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
      addEntry("tool", "approval", `${ev.card.tool}.${ev.card.action} needs approval`);
      setApproval(ev.card);
      status.textContent = "Awaiting approval";
      break;
    case "result": {
      const evidence = (ev.evidence && ev.evidence.length)
        ? `  ·  evidence: ${ev.evidence.join(", ")}`
        : "  ·  evidence: none (read-only)";
      addEntry("result", "result", `${ev.response}${evidence}`);
      setApproval(null);
      status.textContent = "Kernel ready · model gated";
      runBtn.disabled = false;
      break;
    }
    case "error":
      addEntry("error", "error", ev.message);
      setApproval(null);
      status.textContent = "Kernel ready · model gated";
      runBtn.disabled = false;
      break;
    case "cancelled":
      addEntry("error", "cancelled", "task cancelled");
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
  history.prepend(el("li", null, task));
  addEntry("tool", "task", task);
  runBtn.disabled = true;
  status.textContent = "Running";
  try {
    await invoke("start_task", { task });
  } catch (e) {
    addEntry("error", "error", String(e));
    runBtn.disabled = false;
  }
});

approveBtn.addEventListener("click", async () => {
  setApproval(null);
  status.textContent = "Running";
  try {
    await invoke("approve");
  } catch (e) {
    addEntry("error", "error", String(e));
  }
});

denyBtn.addEventListener("click", async () => {
  setApproval(null);
  status.textContent = "Running";
  try {
    await invoke("deny", { reason: "rejected by user" });
  } catch (e) {
    addEntry("error", "error", String(e));
  }
});
