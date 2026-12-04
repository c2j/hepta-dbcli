---
title: Getting started
linkTitle: Getting started
description: Install hepta_dbcli, configure a connection, and run your first query across MySQL, Oracle, GaussDB, or DuckDB.
weight: 10
---

## What hepta_dbcli is {#what-hepta-dbcli-is}

`hepta_dbcli` is a single Rust binary (package `polar-mysql`) that provides database introspection and data tooling across four engines — MySQL / PolarDB-X, Oracle, GaussDB, and DuckDB — through one CLI and one MCP server. It runs in these modes:

- **MCP server** (default): stdio JSON-RPC server with 7 tools, including a read-only `delta_diff`.
- **CLI**: one-shot SQL via `hepta_dbcli cli`.
- **Interactive REPL**: `hepta_dbcli cli -i`.
- **Data tools**: `delta-diff` (cross-database table comparison), `load` (data files → database), and `synth` (synthetic data generation, feature `synth`).

## Install {#install}

**Pre-built binary:** download `hepta_dbcli-<version>-*` from [GitHub Releases](https://github.com/c2j/hepta-dbcli/releases) — Linux x86_64/arm64 and Windows x86_64 are provided; macOS builds from source.

**From source** — Rust 1.89 or later:

```bash
git clone https://github.com/c2j/hepta-dbcli.git
cd hepta-dbcli
cargo build --release -p polar-mysql
# binary: target/release/hepta_dbcli
```

Default features are `oracle-rs`, `oracle`, `gaussdb`, `synth`. Add `--features duckdb` for the embedded DuckDB backend (needs a C++ toolchain; first build is slow).

## Configure a connection {#configure-a-connection}

Environment variable (fastest):

```sh
export HEPTA_DBCLI_URL="mysql://user:pass@127.0.0.1:3306/mydb"
hepta_dbcli check
```

Config file `~/.hepta-dbcli.toml` (the legacy `~/.polardb-mysql.toml` is still read):

```toml
default_connection = "dev"

[connections.dev]
url = "mysql://user:pass@127.0.0.1:3306/mydb"

[connections.ora]
driver = "oracle"
host = "oracle.internal"
port = 1521
user = "scott"
password = "keyring"
database = "FREEPDB1"
```

- `driver` selects the backend; it defaults to `"mysql"`. URL schemes `mysql://`, `oracle://`, `gaussdb://`-style GaussDB URLs, and `duckdb://` (with the `duckdb` feature) are routed to the matching backend.
- `HEPTA_DBCLI_PASSWORD` supplies a password without putting it in config.
- Plaintext passwords migrate to the OS keychain on first successful connection; `password = "keyring"` reads it back.

## Run your first query {#first-query}

```sh
hepta_dbcli check                              # connectivity diagnostic
hepta_dbcli cli --sql "SELECT version()"       # table output
hepta_dbcli cli --sql "SELECT 1" --format json
hepta_dbcli cli --check-connection -v
hepta_dbcli cli -i                             # interactive REPL
```

## Pick a data tool {#pick-a-data-tool}

```sh
# Compare a table between two connections (read-only)
hepta_dbcli delta-diff --left dev --right prod --table orders

# Export differences as CSV/JSONL/JSON, or a SQL patch (--apply-to required for .sql)
hepta_dbcli delta-diff --left dev --right prod --table orders \
  --export diff.csv --strategy auto

# Load JSONL/JSON/CSV files into an existing table in FK-safe order
hepta_dbcli load --data ./export/ --format jsonl

# Synthetic data pipeline (synth feature)
hepta_dbcli synth train --tables users,orders
hepta_dbcli synth generate --models .synth --rows 10000
```

See [CLI reference]({{< relref "cli-reference" >}}) for every flag and [MCP tools]({{< relref "mcp" >}}) for the server surface.
