---
title: MCP tools
linkTitle: MCP tools
description: The seven hepta_dbcli MCP tools, their parameters, and client setup.
weight: 30
---

The `hepta_dbcli` binary is an MCP server named `hepta_dbcli` speaking JSON-RPC over stdio. Source: `dbcli/src/server.rs`.

## Running the server {#running-the-server}

```sh
hepta_dbcli            # default: MCP mode over stdio
hepta_dbcli mcp        # explicit
```

Client config (Claude Desktop / Cursor-style `mcpServers`):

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

Or pass the connection inline:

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

## Tools {#tools}

| Tool | Parameters | Description |
| ---- | ---------- | ----------- |
| `list_connections` | — | All configured connections with status and the default marker |
| `get_database_info` | `connection_name?` | Database version and server information |
| `list_tables` | `connection_name?` | All user tables and views with schema, type, size, and comments |
| `get_table_metadata` | `table_name`, `schema_name?`, `connection_name?` | Columns, primary keys, and indexes; schema-less calls resolve via the dialect's current schema |
| `execute_query` | `sql`, `timeout_ms?`, `max_rows?`, `connection_name?` | Read-only query — SELECT or EXPLAIN only |
| `get_execution_plan` | `sql`, `analyze?`, `format?`, `timeout_ms?`, `connection_name?` | EXPLAIN / EXPLAIN ANALYZE plan |
| `delta_diff` | see below | Read-only table comparison; returns a JSON report |

`delta_diff` accepts `left_connection`/`right_connection` **or** `left_url`/`right_url` (each side picks one), `table` (or `left_table`/`right_table`), `schema`/`left_schema`/`right_schema`, `key_columns`, `columns`, `exclude_columns`, `where_condition`, `strategy` (`auto`/`hashdiff`/`joindiff`/`bucketdiff`/`iblt`/`keyeddiff`/`naivediff`/`minusdiff`), `minus_max_cells`, `consistency` (`snapshot`/`none`), and related sampling controls. It is compare-only: incremental windows, checkpoints, file export, and `--apply-to` SQL patches are CLI-only (`hepta_dbcli delta-diff`).

## Multi-backend {#multi-backend}

One server fronts every configured backend — `mysql://` / PolarDB-X, `oracle://`, GaussDB, and `duckdb://` (with the `duckdb` feature). `driver = "oracle"` in a config entry forces the Oracle backend regardless of URL shape. Connections open lazily and are cached; `list_connections` reports live status.

## Errors {#errors}

Tool errors surface as MCP errors with backend-specific detail (SQLSTATE/context where the driver provides it). Passwords in URLs are redacted from messages and logs.
