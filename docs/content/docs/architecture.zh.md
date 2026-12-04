---
title: 架构
linkTitle: 架构
description: hepta-dbcli 内部结构——后端 trait 层、feature 开关与模块地图。
weight: 40
---

## 仓库布局 {#repo-layout}

hepta-dbcli 是只有一个成员 crate 的 Cargo workspace:根 `Cargo.toml` 为虚拟 manifest(`members = ["dbcli"]`),`dbcli/` 内是 package `polar-mysql`,产出 `hepta_dbcli` 二进制(以及 `polar_mysql` 库)。workspace 版本 **0.5.15**,许可证 MIT OR Apache-2.0,`rust-version = 1.89`。

```
dbcli/src/
├── main.rs          # clap 入口;子命令 + MCP 启动
├── cli.rs           # 一次性 SQL 执行、输出渲染、只读强制
├── interactive.rs   # REPL(rustyline + MySQL/Oracle 感知的分词器)
├── config.rs        # ~/.hepta-dbcli.toml 解析、URL 构建、keyring
├── server.rs        # rmcp MCP 服务(DbMcp,7 个工具)
├── output.rs        # 表格格式化
├── tabular.rs       # jsonl/json/csv 读取器 + 目标类型转换(供 load 使用)
├── graph.rs         # 共享图算法(拓扑排序、SCC),供 synth/load 规划使用
├── queries.rs       # 旧版 MySQL SQL 字符串(仍被 check 使用)
├── connection.rs    # 旧版 MySQL 连接辅助
├── logger.rs        # 应用数据目录下的按日滚动日志
├── backend/         # 多数据库抽象层
│   ├── mod.rs       # DbPool / DbConn / Dialect trait、BackendFactory、QueryResult
│   ├── factory.rs   # BackendRegistry——scheme → factory 路由
│   ├── mysql/       # MySQL / PolarDB-X 后端(mysql_async)
│   ├── oracle/      # Oracle 后端(feature `oracle`;oracle-rs + 原生回退)
│   └── duckdb/      # 内嵌 DuckDB 后端(feature `duckdb`)
├── delta_diff/      # 跨库表比对引擎 + CLI
├── load/            # `load` 子命令——文件 → 数据库,外键安全顺序
└── synth/           # 合成数据流水线(feature `synth`)
```

## 后端抽象 {#backend-abstraction}

每个数据库实现三个 trait(`backend/mod.rs`):

```rust
trait DbPool: Send + Sync { async fn acquire(&self) -> Result<Box<dyn DbConn + Send>>; }
trait DbConn: Send { async fn query(&mut self, sql: &str) -> Result<QueryResult>; fn dialect(&self) -> &dyn Dialect; }
trait Dialect: Send + Sync { /* database_info、add_limit、类型映射等 */ }
```

外加一个 `BackendFactory`。`factory.rs` 按 URL scheme 路由到 factory,因此 `cli`、`interactive`、`server`、`delta_diff`、`load`、`synth` 在所有后端上无需改动即可工作。新增数据库 = 实现这组 trait 并注册 factory。

## Feature 开关 {#feature-flags}

取自 `dbcli/Cargo.toml`:

| Feature | 默认 | 作用 |
| ------- | ---- | ---- |
| `oracle-rs` | 是 | 纯 Rust Oracle 驱动(`oracle-rs`) |
| `oracle` | 是 | Oracle 后端,含面向 Oracle 11g 的原生客户端回退 |
| `gaussdb` | 是 | GaussDB 后端(git 依赖 `c2j/rust-opengauss` 的 `gaussdb` crate) |
| `synth` | 是 | `synth` 子命令及 `rand`、`rand_distr`、`serde_yaml`、`fake` 依赖 |
| `duckdb` | 否 | 内嵌 DuckDB 后端(捆绑 C++ 构建) |
| `integration` | 否 | 仅测试用,门控数据库集成测试 |

GitHub Release 预编译二进制自 **0.5.0** 起与默认 feature 集一致;DuckDB 需要源码构建。

## 运行模式 {#modes}

一个二进制,多种形态:MCP 服务(默认)、`cli` 一次性 SQL、`cli -i` REPL、`check` 诊断、`store-password` 钥匙串工具、`delta-diff`、`load` 与 `synth`。结构化日志写入应用数据目录下按日滚动的文件;密码存于操作系统钥匙串,明文自动迁移。
