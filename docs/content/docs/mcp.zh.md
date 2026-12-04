---
title: MCP 工具
linkTitle: MCP 工具
description: hepta_dbcli 的七个 MCP 工具、参数与客户端接入方式。
weight: 30
---

`hepta_dbcli` 二进制是一个名为 `hepta_dbcli` 的 MCP 服务,通过 stdio 传输 JSON-RPC。源码:`dbcli/src/server.rs`。

## 启动服务 {#running-the-server}

```sh
hepta_dbcli            # 默认:MCP 模式,stdio 传输
hepta_dbcli mcp        # 显式指定
```

客户端配置(Claude Desktop / Cursor 风格 `mcpServers`):

```json
{
  "mcpServers": {
    "hepta_dbcli": {
      "command": "/path/to/hepta_dbcli",
      "args": ["mcp", "--config", "/path/to/hepta-dbcli.toml"]
    }
  }
}
```

也可以内联传入连接信息:

```json
{
  "mcpServers": {
    "hepta_dbcli": {
      "command": "/path/to/hepta_dbcli",
      "env": {
        "HEPTA_DBCLI_URL": "mysql://user:pass@127.0.0.1:3306/mydb"
      }
    }
  }
}
```

## 工具清单 {#tools}

| 工具 | 参数 | 说明 |
| ---- | ---- | ---- |
| `list_connections` | — | 所有已配置连接及状态与默认连接标记 |
| `get_database_info` | `connection_name?` | 数据库版本与服务器信息 |
| `list_tables` | `connection_name?` | 全部用户表与视图,含 schema、类型、大小与注释 |
| `get_table_metadata` | `table_name`、`schema_name?`、`connection_name?` | 列、主键与索引;不带 schema 时按方言的当前 schema 解析 |
| `execute_query` | `sql`、`timeout_ms?`、`max_rows?`、`connection_name?` | 只读查询——仅 SELECT 或 EXPLAIN |
| `get_execution_plan` | `sql`、`analyze?`、`format?`、`timeout_ms?`、`connection_name?` | EXPLAIN / EXPLAIN ANALYZE 执行计划 |
| `delta_diff` | 见下 | 只读表比对,返回 JSON 报告 |

`delta_diff` 每侧二选一:`left_connection`/`right_connection` 或 `left_url`/`right_url`;另有 `table`(或 `left_table`/`right_table`)、`schema`/`left_schema`/`right_schema`、`key_columns`、`columns`、`exclude_columns`、`where_condition`、`strategy`(`auto`/`hashdiff`/`joindiff`/`bucketdiff`/`iblt`/`keyeddiff`/`naivediff`/`minusdiff`)、`minus_max_cells`、`consistency`(`snapshot`/`none`)及相关采样控制。它仅做比对:增量窗口、checkpoint、文件导出与 `--apply-to` SQL 补丁只在 CLI(`hepta_dbcli delta-diff`)可用。

## 多后端 {#multi-backend}

一个服务前置所有已配置后端——`mysql://` / PolarDB-X、`oracle://`、GaussDB,以及(启用 `duckdb` feature 时)`duckdb://`。配置条目中 `driver = "oracle"` 可无视 URL 形态强制走 Oracle 后端。连接惰性建立并缓存;`list_connections` 报告实时状态。

## 错误 {#errors}

工具错误以 MCP error 返回,携带后端相关细节(驱动提供时含 SQLSTATE/上下文)。URL 中的密码在消息与日志中都会脱敏。
