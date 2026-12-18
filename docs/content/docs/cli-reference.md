---
title: CLI reference
linkTitle: CLI reference
description: Every hepta_dbcli subcommand and flag — cli, check, store-password, delta-diff, load, synth.
weight: 20
---

Facts below come from the clap definitions in `dbcli/src/main.rs`, `dbcli/src/delta_diff/cmd.rs`, `dbcli/src/load/cmd.rs`, and `dbcli/src/synth/cmd.rs`.

## Synopsis {#synopsis}

```text
hepta_dbcli [OPTIONS] [COMMAND]

COMMANDS:
    mcp           Run as MCP server (default when no subcommand given)
    check         Test database connectivity and exit
    store-password  Store password in OS keychain
    delta-diff    Compare table data between two connections (read-only)
    load          Load data files (JSONL/JSON/CSV) into an existing database
    synth         Synthetic data generation (train / rules-draft / generate / validate / report)
    cli           Execute SQL from command line
```

`synth` exists only when built with the default `synth` feature. `load` requires the target tables to already exist with matching structure — no schema mapping, no DDL.

## cli {#cli}

Executes SQL from `--sql`, `--file`, or stdin. DML and DDL are supported in CLI mode.

| Flag | Meaning |
| ---- | ------- |
| `-s, --sql <SQL>` | SQL statement to execute |
| `-f, --file <FILE>` | Read SQL from file |
| `-i, --interactive` | Enter interactive REPL |
| `--check-connection` | Test connectivity without executing SQL |
| `-v, --verbose` | Detailed connection info (with `--check-connection`) |
| `--format <FMT>` | `table` (default), `json`, `vertical`, `csv` |
| `--statement-timeout` | Statement timeout e.g. `"30s"`, `"5min"` |
| `--connection-max-lifetime` | Recycle connections after e.g. `"10min"` |
| `--timeout-action` | `"cancel"` (default) or `"disconnect"` |
| `--no-history` | Skip persistent per-connection SQL history (REPL) |

## check {#check}

Connectivity diagnostic; `-v` adds server details. `hepta_dbcli cli --check-connection -v` is equivalent.

## store-password {#store-password}

Stores a password in the OS keychain (interactive prompt on TTY, stdin line when piped). Honors `--name`/`--config` globals.

## delta-diff {#delta-diff}

Compares table data between two connections (or inline URLs) and reports differences. Read-only.

```sh
hepta_dbcli delta-diff --left dev --right prod --table orders
hepta_dbcli delta-diff --left-url duckdb:///tmp/a.duckdb --right-url duckdb:///tmp/b.duckdb --table t
```

Key options (see `dbcli/src/delta_diff/cmd.rs` for the full list):

| Flag | Meaning |
| ---- | ------- |
| `--left` / `--right` | Connection names (mutually exclusive with `--left-url` / `--right-url`) |
| `--left-url` / `--right-url` | Inline data-source URLs, no config entry needed |
| `--table` / `--left-table` / `--right-table` | Table name(s); `--table` conflicts with the per-side variants |
| `--schema`, `--left-schema`, `--right-schema` | Schema overrides |
| `--key` | Comparison key columns (comma-separated) when auto-discovery fails |
| `--columns` / `--exclude-columns` | Include/exclude columns from comparison |
| `--where` | WHERE condition applied to both sides (semicolons forbidden; conflicts with `--update-column`) |
| `--update-column` + `--update-since` | Incremental window (`--update-since` requires `--update-column`; mutually exclusive with `--where`) |
| `--strategy` | `auto` (default), `hashdiff`, `joindiff`, `bucketdiff`, `iblt`, `keyeddiff`, `naivediff`, `minusdiff` |
| `--consistency` | `snapshot` (default) or `none` |
| `--recheck` | Re-verify diffs against live rows |
| `--sample`, `--sample-mode` | Row sampling for difference display (`diverse` default) |
| `--summary-only`, `--wide` | Output controls |
| `--dry-run` | Plan without executing |
| `--format`, `--output` | Report format (`table` default) and destination |
| `--export <file>` | Write all diffs; suffix infers format (csv/jsonl/json/sql) |
| `--export-format`, `--export-rows` | Override export format; include full row values |
| `--apply-to left\|right` | Required for `.sql` exports — which side the patch transforms into the other |
| `--checkpoint <file>` | Resume support via checkpoint file |
| `--iblt-capacity`, `--iblt-auto-capacity`, `--strict` | IBLT strategy tuning |
| `--fetch-all-threshold`, `--naive-max-rows` | keyeddiff / naivediff guards |
| `--threads`, `--statement-timeout` | Parallelism (default 4) and per-statement timeout (default 300s) |
| `--verbose`, `--rtrim-char-columns`, `--no-fetch-sample`, `--minus-max-cells`, `--bisection-factor`, `--bisection-threshold` | Misc engine controls |

## load {#load}

Loads data files into an existing database in foreign-key-safe order; per-table transactions, parameterized inserts, fail-fast rollback, per-table audit.

```sh
hepta_dbcli load --data ./export/ --format jsonl
```

`LoadArgs` options: `--data` (required), `--format` (`auto` default; jsonl/json/csv), `--schema`, `--tables` (comma-separated filter), `--dry-run`, `--strict-columns`. Read-only gate, connection resolution, file discovery, and STRICT column-set validation happen before any write.

## synth {#synth}

Synthetic data generation pipeline (feature `synth`, on by default):

| Subcommand | Purpose |
| ---------- | ------- |
| `train` | Train table models from database samples (`--tables`, `--schema`, `--output` default `.synth`, `--sample` default 10000, `--rules`, `--holdout-ratio` default 0.1, `--no-cardinality`) |
| `rules-draft` | Draft a rules YAML from database foreign keys |
| `generate` | Generate data from trained models (`--models` dir default `.synth`, `--rules` default `synth-rules.yaml`, `--output` default `synth-out`, `--rows` default 100, `--seed`, `--format` csv/jsonl/json/sql) |
| `validate` | Validate a trained model file (`-m, --model`) |
| `report` | Score generated data against the train holdout baseline |

**Parent-key capacity constraint (referenced primary/unique keys):** when generating
without `--data`, a referenced parent key must be able to supply at least as many
distinct values as the table's row count. The capacity comes from the trained model
(observed values inside the trained `[min, max]` range, including the quantization
grid), so a model trained on a small sample bounds the feasible row count — e.g. a
`users.id` model covering 500 distinct values cannot back a `users: 1000` table.
`synth report` / `generate` precheck this and fail fast with an actionable error
instead of exhausting redraws; raise `train --sample` to widen the learned value
space, or lower `rules.<table>.rows` / the global `--rows`.

## Global options {#global-options}

`--config <PATH>` and `--name <NAME>` apply to all subcommands, matching the config resolution described in [Getting started]({{< relref "getting-started" >}}#configure-a-connection).
