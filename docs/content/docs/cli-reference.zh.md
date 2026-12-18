---
title: CLI 参考
linkTitle: CLI 参考
description: hepta_dbcli 的全部子命令与参数 —— cli、check、store-password、delta-diff、load、synth。
weight: 20
---

以下内容取自 `dbcli/src/main.rs`、`dbcli/src/delta_diff/cmd.rs`、`dbcli/src/load/cmd.rs` 与 `dbcli/src/synth/cmd.rs` 中的 clap 定义。

## 用法概要 {#synopsis}

```text
hepta_dbcli [OPTIONS] [COMMAND]

COMMANDS:
    mcp           以 MCP 服务运行(不带子命令时的默认行为)
    check         测试数据库连通性后退出
    store-password  将密码存入操作系统钥匙串
    delta-diff    比对两个连接间的表数据(只读)
    load          把数据文件(JSONL/JSON/CSV)载入已存在的数据库
    synth         合成数据生成(train / rules-draft / generate / validate / report)
    cli           从命令行执行 SQL
```

`synth` 仅在默认 `synth` feature 构建时存在。`load` 要求目标表已存在且结构匹配——不做 schema 映射、不执行 DDL。

## cli {#cli}

通过 `--sql`、`--file` 或 stdin 执行 SQL;CLI 模式支持 DML 与 DDL。

| 参数 | 说明 |
| ---- | ---- |
| `-s, --sql <SQL>` | 要执行的 SQL 语句 |
| `-f, --file <FILE>` | 从文件读取 SQL |
| `-i, --interactive` | 进入交互式 REPL |
| `--check-connection` | 仅测试连通性,不执行 SQL |
| `-v, --verbose` | 详细连接信息(配合 `--check-connection`) |
| `--format <FMT>` | `table`(默认)、`json`、`vertical`、`csv` |
| `--statement-timeout` | 语句超时,如 `"30s"`、`"5min"` |
| `--connection-max-lifetime` | 连接回收周期,如 `"10min"` |
| `--timeout-action` | `"cancel"`(默认)或 `"disconnect"` |
| `--no-history` | 跳过按连接持久化的 SQL 历史(REPL) |

## check {#check}

连通性诊断;`-v` 输出服务器详情。`hepta_dbcli cli --check-connection -v` 等价。

## store-password {#store-password}

将密码存入操作系统钥匙串(TTY 下交互式提示,管道输入读 stdin 一行)。遵循 `--name`/`--config` 全局参数。

## delta-diff {#delta-diff}

比对两个连接(或内联 URL)间的表数据并报告差异。只读。

```sh
hepta_dbcli delta-diff --left dev --right prod --table orders
hepta_dbcli delta-diff --left-url duckdb:///tmp/a.duckdb --right-url duckdb:///tmp/b.duckdb --table t
```

主要选项(完整列表见 `dbcli/src/delta_diff/cmd.rs`):

| 参数 | 说明 |
| ---- | ---- |
| `--left` / `--right` | 连接名(与 `--left-url` / `--right-url` 互斥) |
| `--left-url` / `--right-url` | 内联数据源 URL,无需配置条目 |
| `--table` / `--left-table` / `--right-table` | 表名;`--table` 与按侧指定互斥 |
| `--schema`、`--left-schema`、`--right-schema` | Schema 覆盖 |
| `--key` | 比对键列(逗号分隔),自动发现失败时指定 |
| `--columns` / `--exclude-columns` | 参与/排除比对的列 |
| `--where` | 同时作用于两侧的 WHERE 条件(禁止分号;与 `--update-column` 互斥) |
| `--update-column` + `--update-since` | 增量窗口(`--update-since` 必须配合 `--update-column`;与 `--where` 互斥) |
| `--strategy` | `auto`(默认)、`hashdiff`、`joindiff`、`bucketdiff`、`iblt`、`keyeddiff`、`naivediff`、`minusdiff` |
| `--consistency` | `snapshot`(默认)或 `none` |
| `--recheck` | 对实时行复核差异 |
| `--sample`、`--sample-mode` | 差异展示的行采样(`diverse` 为默认) |
| `--summary-only`、`--wide` | 输出控制 |
| `--dry-run` | 只出计划不执行 |
| `--format`、`--output` | 报告格式(`table` 默认)与目标 |
| `--export <file>` | 写出全部差异;后缀推断格式(csv/jsonl/json/sql) |
| `--export-format`、`--export-rows` | 覆盖导出格式;包含完整行值 |
| `--apply-to left\|right` | `.sql` 导出必填——补丁把哪一侧变成另一侧 |
| `--checkpoint <file>` | 通过 checkpoint 文件断点续跑 |
| `--iblt-capacity`、`--iblt-auto-capacity`、`--strict` | IBLT 策略调优 |
| `--fetch-all-threshold`、`--naive-max-rows` | keyeddiff / naivediff 保护阈值 |
| `--threads`、`--statement-timeout` | 并行度(默认 4)与单语句超时(默认 300 秒) |
| `--verbose`、`--rtrim-char-columns`、`--no-fetch-sample`、`--minus-max-cells`、`--bisection-factor`、`--bisection-threshold` | 其他引擎控制项 |

## load {#load}

按外键安全顺序把数据文件载入已存在的数据库;按表事务、参数化插入、失败快速回滚、逐表审计。

```sh
hepta_dbcli load --data ./export/ --format jsonl
```

`LoadArgs` 选项:`--data`(必填)、`--format`(`auto` 默认;jsonl/json/csv)、`--schema`、`--tables`(逗号分隔过滤)、`--dry-run`、`--strict-columns`。写入前依次经过只读门禁、连接解析、文件发现与 STRICT 列集合校验。

## synth {#synth}

合成数据生成流水线(feature `synth`,默认开启):

| 子命令 | 用途 |
| ------ | ---- |
| `train` | 从数据库采样训练表模型(`--tables`、`--schema`、`--output` 默认 `.synth`、`--sample` 默认 10000、`--rules`、`--holdout-ratio` 默认 0.1、`--no-cardinality`) |
| `rules-draft` | 从数据库外键起草 rules YAML |
| `generate` | 用训练好的模型生成数据(`--models` 目录默认 `.synth`、`--rules` 默认 `synth-rules.yaml`、`--output` 默认 `synth-out`、`--rows` 默认 100、`--seed`、`--format` csv/jsonl/json/sql) |
| `validate` | 校验训练好的模型文件(`-m, --model`) |
| `report` | 对照 train 的 holdout 基线为生成数据评分 |


**父键容量约束（被引用的主键/唯一键）**：省略 `--data` 现场生成时，被引用父键可提供的
唯一值数量必须不少于该表行数。容量来自训练模型（训练 `[min, max]` 值域内的观测值，
含量化网格），因此小样本训练的模型会限制可行行数——例如 `users.id` 模型仅覆盖 500 个
唯一值时，无法支撑 `users: 1000`。`synth report` / `generate` 会预检并快速报错（附
可操作建议），不再空转重抽；应提高 `train --sample` 扩大学习值域，或调低
`rules.<table>.rows` / 全局 `--rows`。

## 全局参数 {#global-options}

`--config <PATH>` 与 `--name <NAME>` 对所有子命令生效,连接解析方式见[快速上手]({{< relref "getting-started.zh.md" >}}#configure-a-connection)。
