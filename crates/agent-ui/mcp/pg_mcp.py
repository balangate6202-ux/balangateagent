#!/usr/bin/env python3
"""PostgreSQL 量化库 MCP server —— 把用户现有的 A 股量化库(market schema)以**只读**方式
暴露给 agent,补全 baostock 拿不到的结构化数据(多周期 MACD/JDK、资金流、day_intent、筛选)。

设计(同 baostock_mcp.py 框架):
- newline-delimited JSON-RPC 2.0 / stdio,匹配 Rust `StdioMcpTransport`。
- 工具:pg_tables(列表)/ pg_describe(列)/ pg_query(只读 SELECT)。
- **安全**:只允许单条 SELECT/WITH 查询;正则词边界拒绝 insert/update/delete/drop/alter/...;
  禁分号多语句与注释;无 LIMIT 时自动加 LIMIT;行数与序列化都有上限(agent 端还会再截断)。
- **密钥不入源码**:连接口令来自环境变量 PG_PASSWORD(同量化脚本),缺失则工具报错而非崩溃。
- 关键:stdout 强制 UTF-8 字节,避免 Windows cp936 污染 JSON-RPC 流。
"""
import json
import os
import re
import sys

_RPC_OUT = sys.stdout
sys.stdout = sys.stderr  # 任何库的 print 噪音都去 stderr(Rust 侧 null 掉)

import psycopg2  # noqa: E402

_CONN = None
_MAX_ROWS = 500


def _connect():
    """连接量化库。密码来源(都不入源码):
    1) 环境变量 PG_PASSWORD(若已设);否则
    2) 不传 password,由 libpq 自动读标准密码文件
       %APPDATA%\\postgresql\\pgpass.conf(Windows)/ ~/.pgpass(Unix),
       行格式:host:port:dbname:user:password,如 localhost:5432:eastmoney:postgres:你的密码
    两者都没有时连接会失败 → 报错(不崩溃)。"""
    global _CONN
    if _CONN is not None and _CONN.closed == 0:
        return _CONN
    kwargs = dict(
        host=os.environ.get("PG_HOST", "localhost"),
        port=int(os.environ.get("PG_PORT", "5432")),
        user=os.environ.get("PG_USER", "postgres"),
        dbname=os.environ.get("PG_DATABASE", "eastmoney"),
        connect_timeout=8,
    )
    password = os.environ.get("PG_PASSWORD")
    if password:
        kwargs["password"] = password  # else libpq reads pgpass.conf / ~/.pgpass
    _CONN = psycopg2.connect(**kwargs)
    _CONN.set_session(readonly=True, autocommit=True)  # 双保险:会话只读
    return _CONN


def _send(obj):
    data = (json.dumps(obj, ensure_ascii=False, default=str) + "\n").encode("utf-8")
    _RPC_OUT.buffer.write(data)
    _RPC_OUT.buffer.flush()


def _result(req_id, result):
    _send({"jsonrpc": "2.0", "id": req_id, "result": result})


def _error(req_id, code, message):
    _send({"jsonrpc": "2.0", "id": req_id, "error": {"code": code, "message": message}})


def _text_content(payload):
    text = payload if isinstance(payload, str) else json.dumps(payload, ensure_ascii=False, default=str)
    return {"content": [{"type": "text", "text": text}]}


_FORBIDDEN = re.compile(
    r"\b(insert|update|delete|drop|alter|truncate|grant|revoke|copy|vacuum|merge|call|create)\b",
    re.IGNORECASE,
)


def _safe_select(sql):
    s = sql.strip().rstrip(";")
    if ";" in s:
        return None, "只允许单条语句(检测到分号)"
    low = s.lower()
    if not (low.startswith("select") or low.startswith("with")):
        return None, "只允许 SELECT / WITH 查询"
    if "--" in s or "/*" in s:
        return None, "查询中不允许注释"
    if _FORBIDDEN.search(s):
        return None, "查询包含被禁的写/DDL 关键字"
    if " limit " not in (" " + low + " "):
        s = f"{s} LIMIT {_MAX_ROWS}"
    return s, None


TOOLS = [
    {
        "name": "pg_query",
        "description": "对 A 股量化库(eastmoney)执行**只读 SELECT** 查询并返回行。先用 pg_tables/"
        "pg_describe 了解表结构。常用表:kline_day/weekly/monthly、multiframe_context(多周期 "
        "MACD/JDK 32列)、day_intent、strategy_signals、moneyflow 等。自动加 LIMIT。",
        "inputSchema": {
            "type": "object",
            "properties": {"sql": {"type": "string", "description": "单条 SELECT/WITH 查询"}},
            "required": ["sql"],
        },
    },
    {
        "name": "pg_tables",
        "description": "列出库中的表(schema.table)。不确定有哪些数据时先用它。",
        "inputSchema": {
            "type": "object",
            "properties": {"like": {"type": "string", "description": "可选:表名包含的子串过滤"}},
        },
    },
    {
        "name": "pg_describe",
        "description": "返回某张表的列名与类型。写 SQL 前用它确认列。",
        "inputSchema": {
            "type": "object",
            "properties": {"table": {"type": "string", "description": "表名(可含 schema.)"}},
            "required": ["table"],
        },
    },
]


def _run(sql, params=None):
    cur = _connect().cursor()
    cur.execute(sql, params or ())
    cols = [d[0] for d in cur.description] if cur.description else []
    rows = cur.fetchmany(_MAX_ROWS)
    cur.close()
    return {"columns": cols, "rows": [list(r) for r in rows], "count": len(rows)}


def _call_pg_query(args):
    safe, err = _safe_select(args.get("sql", ""))
    if err:
        return _text_content(f"查询被拒绝:{err}")
    return _text_content(_run(safe))


def _call_pg_tables(args):
    like = args.get("like")
    sql = (
        "select table_schema, table_name from information_schema.tables "
        "where table_schema not in ('pg_catalog','information_schema')"
    )
    params = ()
    if like:
        sql += " and table_name ilike %s"
        params = (f"%{like}%",)
    sql += " order by 1,2 limit 500"
    return _text_content(_run(sql, params))


def _call_pg_describe(args):
    table = args["table"]
    schema = "public"
    if "." in table:
        schema, table = table.split(".", 1)
    sql = (
        "select column_name, data_type from information_schema.columns "
        "where table_name = %s and table_schema = %s order by ordinal_position"
    )
    return _text_content(_run(sql, (table, schema)))


_DISPATCH = {
    "pg_query": _call_pg_query,
    "pg_tables": _call_pg_tables,
    "pg_describe": _call_pg_describe,
}


def _handle(msg):
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        _result(req_id, {
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "pg-quant", "version": "0.1.0"},
        })
    elif method == "notifications/initialized":
        pass
    elif method == "tools/list":
        _result(req_id, {"tools": TOOLS})
    elif method == "tools/call":
        params = msg.get("params", {})
        fn = _DISPATCH.get(params.get("name"))
        if fn is None:
            _error(req_id, -32601, f"unknown tool: {params.get('name')}")
            return
        try:
            _result(req_id, fn(params.get("arguments", {}) or {}))
        except KeyError as exc:
            _error(req_id, -32000, f"缺少环境变量 {exc}(请设置 PG_PASSWORD)")
        except Exception as exc:  # noqa: BLE001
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
    main()
