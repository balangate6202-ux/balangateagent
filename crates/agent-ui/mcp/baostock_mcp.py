#!/usr/bin/env python3
"""baostock MCP server —— 把 A 股历史数据(baostock,免 key)暴露成 MCP 工具。

设计:这是 agent 的一个 **MCP 构件**(见 workflow-canvas-design.md):
- 走 newline-delimited JSON-RPC 2.0 / stdio,匹配 Rust `StdioMcpTransport`
  (initialize → notifications/initialized → tools/list → tools/call)。
- **能力(风险)由 agent 端本地 catalog 决定,本 server 不自报**——守住"安全层不被描述层侵入"红线。
- 关键:baostock 的 login/query 会往 stdout 打印("login success!" 等),会污染 JSON-RPC 流。
  因此把 Python 的 sys.stdout 重定向到 stderr(Rust 侧 stderr 被 null),JSON-RPC 只走保存下来的真 stdout。
"""
import json
import sys

# 保存真 stdout 给 JSON-RPC;把全局 stdout 指向 stderr,挡掉 baostock 的 print 噪音。
_RPC_OUT = sys.stdout
sys.stdout = sys.stderr

import baostock as bs  # noqa: E402  (must come after stdout redirect)

_LOGGED_IN = False


def _ensure_login():
    global _LOGGED_IN
    if not _LOGGED_IN:
        bs.login()
        _LOGGED_IN = True


def _send(obj):
    # Write UTF-8 bytes directly: on Windows the console stdout is cp936, which would
    # GBK-encode our Chinese tool descriptions and corrupt the JSON-RPC (UTF-8) stream.
    data = (json.dumps(obj, ensure_ascii=False) + "\n").encode("utf-8")
    _RPC_OUT.buffer.write(data)
    _RPC_OUT.buffer.flush()


def _result(req_id, result):
    _send({"jsonrpc": "2.0", "id": req_id, "result": result})


def _error(req_id, code, message):
    _send({"jsonrpc": "2.0", "id": req_id, "error": {"code": code, "message": message}})


def _text_content(payload):
    """MCP tools/call 标准返回形:content[].text。Rust 侧把整个 result 原样回给模型。"""
    text = payload if isinstance(payload, str) else json.dumps(payload, ensure_ascii=False)
    return {"content": [{"type": "text", "text": text}]}


# ---- 工具定义(描述层;安全层在 agent 的 catalog) ----
TOOLS = [
    {
        "name": "query_kline",
        "description": "查询 A 股历史 K 线(日/周/月)。code 形如 'sh.600519' 或 'sz.000001';"
        "frequency: d=日 w=周 m=月;返回 date/open/high/low/close/volume/amount/pctChg。",
        "inputSchema": {
            "type": "object",
            "properties": {
                "code": {"type": "string", "description": "证券代码,如 sh.600519 / sz.000001"},
                "start_date": {"type": "string", "description": "起始日 YYYY-MM-DD"},
                "end_date": {"type": "string", "description": "结束日 YYYY-MM-DD"},
                "frequency": {"type": "string", "enum": ["d", "w", "m"], "default": "d"},
            },
            "required": ["code"],
        },
    },
    {
        "name": "query_basic",
        "description": "查询 A 股基本信息:名称、上市日、退市日、类型、状态。code 形如 'sh.600519'。",
        "inputSchema": {
            "type": "object",
            "properties": {
                "code": {"type": "string", "description": "证券代码,如 sh.600519"},
            },
            "required": ["code"],
        },
    },
]

_KLINE_FIELDS = "date,code,open,high,low,close,volume,amount,pctChg"
# 单次 K 线结果封顶,防止"无日期范围 → 返回全部历史(数千根)"把模型上下文撑爆(见 66k>65k 溢出)。
# 约一年的交易日;超出则只保留最近的若干根并标注 truncated。
_MAX_KLINE_ROWS = 250


def _rows_from_rs(rs):
    rows = []
    while (rs.error_code == "0") and rs.next():
        rows.append(rs.get_row_data())
    return rows


def _call_query_kline(args):
    _ensure_login()
    code = args["code"]
    rs = bs.query_history_k_data_plus(
        code,
        _KLINE_FIELDS,
        start_date=args.get("start_date", ""),
        end_date=args.get("end_date", ""),
        frequency=args.get("frequency", "d"),
        adjustflag="2",  # 前复权
    )
    if rs.error_code != "0":
        return _text_content(f"baostock 错误: {rs.error_msg}")
    rows = _rows_from_rs(rs)
    total = len(rows)
    truncated = total > _MAX_KLINE_ROWS
    if truncated:
        rows = rows[-_MAX_KLINE_ROWS:]  # 保留最近的
    return _text_content({
        "fields": _KLINE_FIELDS.split(","),
        "rows": rows,
        "count": len(rows),
        "total": total,
        "truncated": truncated,
        "note": ("仅返回最近 %d 根(共 %d 根);需更早数据请用 start_date/end_date 缩小范围"
                 % (_MAX_KLINE_ROWS, total)) if truncated else "",
    })


def _call_query_basic(args):
    _ensure_login()
    rs = bs.query_stock_basic(code=args["code"])
    if rs.error_code != "0":
        return _text_content(f"baostock 错误: {rs.error_msg}")
    rows = _rows_from_rs(rs)
    return _text_content({"fields": rs.fields, "rows": rows})


_DISPATCH = {"query_kline": _call_query_kline, "query_basic": _call_query_basic}


def _handle(msg):
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        _result(req_id, {
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "baostock", "version": "0.1.0"},
        })
    elif method == "notifications/initialized":
        pass  # notification, no reply
    elif method == "tools/list":
        _result(req_id, {"tools": TOOLS})
    elif method == "tools/call":
        params = msg.get("params", {})
        name = params.get("name")
        args = params.get("arguments", {}) or {}
        fn = _DISPATCH.get(name)
        if fn is None:
            _error(req_id, -32601, f"unknown tool: {name}")
            return
        try:
            _result(req_id, fn(args))
        except Exception as exc:  # noqa: BLE001  返回错误而非崩溃
            _error(req_id, -32000, f"{type(exc).__name__}: {exc}")
    elif req_id is not None:
        _error(req_id, -32601, f"unknown method: {method}")


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        _handle(msg)


if __name__ == "__main__":
    try:
        main()
    finally:
        if _LOGGED_IN:
            bs.logout()
