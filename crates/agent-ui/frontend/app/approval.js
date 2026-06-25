// 统一审批卡:同一组件渲染"工具 L2/L3"与"云端外发(egress)"两类待确认动作。
// 字段对齐;egress 卡 risk 也标 L3。点按钮带 approval_id 调命令(后端再校验 id)。
// 所有模型/工具字符串只走文本插值(Preact 默认转义),绝不 innerHTML。
import { html } from "../vendor/preact-htm.standalone.js";
import { t } from "./i18n.js";

const { invoke } = window.__TAURI__.core;

export function ApprovalCard({ card }) {
  if (!card) {
    return html`<div class="approval empty">${t("no_approval")}</div>`;
  }
  const title = card.tool ? `${card.tool}.${card.action}` : `${card.provider} · ${card.model}`;
  const lines = card.reasons || card.categories || [];
  const risk = card.risk ?? "L3"; // egress 外发统一标 L3,风险呈现一致
  const id = card.approval_id;
  return html`
    <div class="approval">
      <div class="approval-head"><b>${title}</b> · <span class="risk">${risk}</span></div>
      ${lines.map((line) => html`<div class="approval-reason">${line}</div>`)}
      <pre class="approval-params">${JSON.stringify(card.parameters ?? {}, null, 2)}</pre>
      <div class="approval-actions">
        <button onClick=${() => invoke("approve", { approvalId: id })}>${t("approve")}</button>
        <button onClick=${() => invoke("deny", { approvalId: id, reason: "rejected by user" })}>
          ${t("deny")}
        </button>
      </div>
    </div>
  `;
}
