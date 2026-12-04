---
title: 快速上手
linkTitle: 快速上手
description: 安装 hepta_dbcli、配置连接,并在 MySQL、Oracle、GaussDB 或 DuckDB 上运行第一个查询。
weight: 10
---

## hepta_dbcli 是什么 {#what-hepta-dbcli-is}

`hepta_dbcli` 是单一 Rust 二进制(crate `polar-mysql`),通过统一的 CLI 与 MCP 服务为四种数据库引擎——MySQL / PolarDB-X、Oracle、GaussDB、DuckDB——提供内省与数据工具。运行模式:

- **MCP 服务**(默认):stdio JSON-RPC 服务,共 7 个工具,含只读 `delta_diff`。
- **CLI**:通过 `hepta_dbcli cli` 一次性执行 SQL。
- **交互式 REPL**:`hepta_dbcli cli -i`。
- **数据工具**:`delta-diff`(跨库表比对)、`load`(数据文件导入数据库)、`synth`(合成数据生成,feature `synth`)。

## 安装 {#install}

**预编译二进制:** 从 [GitHub Releases](https://github.com/c2j/hepta-dbcli/releases) 下载 `hepta_dbcli-<version>-*`——提供 Linux x86_64/arm64 与 Windows x86_64;macOS 从源码构建。

**源码构建** —— 需要 Rust 1.89 或更高版本:

```bash
git clone https://github.com/c2j/hepta-dbcli.git
cd hepta-dbcli
cargo build --release -p polar-mysql
# 产物:target/release/hepta_dbcli
```

默认 feature 为 `oracle-rs`、`oracle`、`gaussdb`、`synth`。内嵌 DuckDB 后端加 `--features duckdb`(需要 C++ 工具链,首次构建较慢)。

## 配置连接 {#configure-a-connection}

环境变量(最快):

```sh
export HEPTA_DBCLI_URL="mysql://user:pass@127.0.0.1:3306/mydb"
hepta_dbcli check
```

配置文件 `~/.hepta-dbcli.toml`(仍会读取旧的 `~/.polardb-mysql.toml`):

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

- `driver` 选择后端,默认为 `"mysql"`。URL scheme `mysql://`、`oracle://`、GaussDB 风格 URL 与 `duckdb://`(需 `duckdb` feature)会路由到对应后端。
- `HEPTA_DBCLI_PASSWORD` 可在不写入配置的情况下提供密码。
- 明文密码在首次成功连接时迁移到操作系统钥匙串;`password = "keyring"` 用于读取。

## 运行第一个查询 {#first-query}

```sh
hepta_dbcli check                              # 连通性诊断
hepta_dbcli cli --sql "SELECT version()"       # 表格输出
hepta_dbcli cli --sql "SELECT 1" --format json
hepta_dbcli cli --check-connection -v
hepta_dbcli cli -i                             # 交互式 REPL
```

## 选择数据工具 {#pick-a-data-tool}

```sh
# 比对两个连接间的同名表(只读)
hepta_dbcli delta-diff --left dev --right prod --table orders

# 差异导出为 CSV/JSONL/JSON,或生成 SQL 补丁(.sql 必须带 --apply-to)
hepta_dbcli delta-diff --left dev --right prod --table orders \
  --export diff.csv --strategy auto

# 按外键安全顺序把 JSONL/JSON/CSV 文件载入已存在的表
hepta_dbcli load --data ./export/ --format jsonl

# 合成数据流水线(synth feature)
hepta_dbcli synth train --tables users,orders
hepta_dbcli synth generate --models .synth --rows 10000
```

全部参数见 [CLI 参考]({{< relref "cli-reference" >}}),服务端接口见 [MCP 工具]({{< relref "mcp" >}})。
