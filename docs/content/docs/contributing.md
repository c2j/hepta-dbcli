---
title: Contributing
linkTitle: Contributing
description: How to build, test, and contribute to hepta-dbcli.
weight: 50
---

## Prerequisites {#prerequisites}

- Rust **1.89+** (stable; `rust-version` is enforced by Cargo)
- For integration tests: a running MySQL (`HEPTA_DBCLI_TEST_URL=mysql://mcp:testpass@127.0.0.1:3306/testdb`) and, for Oracle, `POLARDB_ORACLE_TEST_URL`
- Clippy on Ubuntu needs `libdbus-1-dev` and `pkg-config`

## Common commands {#common-commands}

```bash
cargo build --release -p polar-mysql                    # binary: target/release/hepta_dbcli
cargo build --release -p polar-mysql --features duckdb  # + embedded DuckDB (slow first build)

cargo fmt --all -- --check          # CI gate 1
cargo clippy --all --all-targets    # CI gate 2
cargo test --all                    # unit tests, no DB needed
cargo test --all --features integration   # integration tests skip themselves without DB env
```

CI order matters: fmt → clippy → test. The workspace root is a virtual manifest, so feature flags go through `--all --features ...`.

## Repository layout {#repo-layout}

- `dbcli/` — the single crate (`polar-mysql` package, `hepta_dbcli` binary + `polar_mysql` lib)
- `tests/` — integration test targets gated by `required-features`
- `scripts/` — helper scripts
- `docs/` — this documentation site; `UserGuide.md` at the root is the user-facing guide

## Conventions {#conventions}

- The repo follows a TDD workflow — see `AGENTS.md` for the full checklist (red → green → refactor, gate commands, commit rules).
- License: MIT OR Apache-2.0 dual.
- Adding a database backend means implementing `DbPool`/`DbConn`/`Dialect` + a `BackendFactory` and registering it in `backend/factory.rs` — see [Architecture]({{< relref "architecture" >}}).

## Where to go next {#next}

- [Architecture]({{< relref "architecture" >}}) — backend traits and feature matrix.
- [CLI reference]({{< relref "cli-reference" >}}) — the surface area you may be extending.
