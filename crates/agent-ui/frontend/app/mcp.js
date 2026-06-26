// MCP 管理视图:列出 agent 已连接的 MCP 服务器(如 baostock)及其工具。
// 借鉴 Claude Code 的 MCPListPanel:服务器 + 连接状态 + 每服务器的工具清单。
// v1 只读展示(数据来自后端已连接的 McpConn);增删配置留下一步。
// 文本只走插值(默认转义),绝不 innerHTML。
import { html, useState, useEffect } from "../vendor/preact-htm.standalone.js";
import { t } from "./i18n.js";

const { invoke } = window.__TAURI__.core;

export function McpView() {
  const [servers, setServers] = useState(null); // null = 加载中

  useEffect(() => {
    let alive = true;
    invoke("list_mcp")
      .then((d) => {
        if (alive) setServers((d && d.servers) || []);
      })
      .catch(() => {
        if (alive) setServers([]);
      });
    return () => {
      alive = false;
    };
  }, []);

  if (servers === null) {
    return html`<div class="placeholder-view">${t("thinking")}</div>`;
  }
  if (servers.length === 0) {
    return html`<div class="placeholder-view">${t("mcp_empty")}</div>`;
  }

  return html`
    <div class="mcp-view">
      <h2 class="mcp-title">${t("mcp_servers")}</h2>
      ${servers.map(
        (s) => html`
          <div class="mcp-server" key=${s.server_id}>
            <div class="mcp-server-head">
              <span class=${"mcp-dot" + (s.connected ? " connected" : "")}></span>
              <span class="mcp-name">${s.server_id}</span>
              <span class="mcp-count">
                ${s.connected
                  ? `${s.tool_count} ${t("mcp_tools")}`
                  : s.enabled
                    ? t("mcp_connecting")
                    : t("mcp_disabled")}
              </span>
            </div>
            <ul class="mcp-tools">
              ${(s.tools || []).map(
                (tool) => html`
                  <li class="mcp-tool" key=${tool.name}>
                    <span class="mcp-tool-name">${tool.name}</span>
                    <span class="mcp-tool-desc">${tool.description}</span>
                  </li>
                `,
              )}
            </ul>
          </div>
        `,
      )}
    </div>
  `;
}
