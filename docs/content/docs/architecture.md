---
title: Architecture
linkTitle: Architecture
description: hepta-dbcli internals — the backend trait layer, feature flags, and module map.
weight: 40
---

## Repository layout {#repo-layout}

hepta-dbcli is a Cargo workspace with a single member crate: root `Cargo.toml` is a virtual manifest (`members = ["dbcli"]`), and `dbcli/` holds package `polar-mysql` producing the `hepta_dbcli` binary (plus the `polar_mysql` library). Workspace version **0.5.15**, license MIT OR Apache-2.0, `rust-version = 1.89`.

```
dbcli/src/
├── main.rs          # clap entrypoint; subcommands + MCP bootstrap
├── cli.rs           # one-shot SQL execution, output rendering, read-only enforcement
├── interactive.rs   # REPL (rustyline + MySQL/Oracle-aware tokenizer)
├── config.rs        # ~/.hepta-dbcli.toml parsing, URL building, keyring
├── server.rs        # rmcp MCP server (DbMcp, 7 tools)
├── output.rs        # table formatting
├── tabular.rs       # jsonl/json/csv readers + target-type coercion (used by load)
├── graph.rs         # shared graph algorithms (topo sort, SCC) used by synth/load planning
├── queries.rs       # legacy MySQL SQL strings (still used by check)
├── connection.rs    # legacy MySQL connection helpers
├── logger.rs        # daily rotating log under the app data dir
├── backend/         # multi-database abstraction
│   ├── mod.rs       # DbPool / DbConn / Dialect traits, BackendFactory, QueryResult
│   ├── factory.rs   # BackendRegistry — scheme → factory routing
│   ├── mysql/       # MySQL / PolarDB-X backend (mysql_async)
│   ├── oracle/      # Oracle backend (feature `oracle`; oracle-rs + native fallback)
│   └── duckdb/      # embedded DuckDB backend (feature `duckdb`)
├── delta_diff/      # cross-DB table comparison engine + CLI
├── load/            # `load` subcommand — files → DB in FK-safe order
└── synth/           # synthetic data pipeline (feature `synth`)
```

## Backend abstraction {#backend-abstraction}

Every database implements three traits (`backend/mod.rs`):

```rust
trait DbPool: Send + Sync { async fn acquire(&self) -> Result<Box<dyn DbConn + Send>>; }
trait DbConn: Send { async fn query(&mut self, sql: &str) -> Result<QueryResult>; fn dialect(&self) -> &dyn Dialect; }
trait Dialect: Send + Sync { /* database_info, add_limit, type mapping, … */ }
```

plus a `BackendFactory`. `factory.rs` routes URL schemes to factories, so `cli`, `interactive`, `server`, `delta_diff`, `load`, and `synth` all work unchanged across backends. Adding a database means implementing the traits and registering a factory.

## Feature flags {#feature-flags}

From `dbcli/Cargo.toml`:

| Feature | Default | Adds |
| ------- | ------- | ---- |
| `oracle-rs` | yes | Pure-Rust Oracle driver (`oracle-rs`) |
| `oracle` | yes | Oracle backend incl. native-client fallback for Oracle 11g |
| `gaussdb` | yes | GaussDB backend (git dependency on `c2j/rust-opengauss`'s `gaussdb` crate) |
| `synth` | yes | `synth` subcommand + `rand`, `rand_distr`, `serde_yaml`, `fake` deps |
| `duckdb` | no | Embedded DuckDB backend (bundled C++ build) |
| `integration` | no | Test-only feature gating DB integration tests |

Prebuilt GitHub Release binaries match the default set from **0.5.0**; DuckDB requires a source build.

## Modes {#modes}

One binary, several surfaces: MCP server (default), `cli` one-shot SQL, `cli -i` REPL, `check` diagnostics, `store-password` keychain helper, `delta-diff`, `load`, and `synth`. Structured logs go to a daily-rotating file under the app data dir; passwords live in the OS keychain with plaintext auto-migration.
