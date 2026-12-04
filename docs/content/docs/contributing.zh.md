---
title: 贡献指南
linkTitle: 贡献指南
description: 如何构建、测试并为 hepta-dbcli 做贡献。
weight: 50
---

## 前置要求 {#prerequisites}

- Rust **1.89+**(stable;Cargo 会强制 `rust-version`)
- 集成测试需要:运行中的 MySQL(`HEPTA_DBCLI_TEST_URL=mysql://mcp:testpass@127.0.0.1:3306/testdb`),Oracle 另需 `POLARDB_ORACLE_TEST_URL`
- Ubuntu 上跑 clippy 需要 `libdbus-1-dev` 与 `pkg-config`

## 常用命令 {#common-commands}

```bash
cargo build --release -p polar-mysql                    # 产物:target/release/hepta_dbcli
cargo build --release -p polar-mysql --features duckdb  # + 内嵌 DuckDB(首次构建较慢)

cargo fmt --all -- --check          # CI 门禁 1
cargo clippy --all --all-targets    # CI 门禁 2
cargo test --all                    # 单测,无需数据库
cargo test --all --features integration   # 无 DB 环境变量时集成用例自动跳过
```

CI 顺序有讲究:fmt → clippy → test。workspace 根是虚拟 manifest,feature 参数要写成 `--all --features ...`。

## 仓库布局 {#repo-layout}

- `dbcli/`——唯一的 crate(`polar-mysql` package,`hepta_dbcli` 二进制 + `polar_mysql` 库)
- `tests/`——由 `required-features` 门控的集成测试目标
- `scripts/`——辅助脚本
- `docs/`——本文档站;根目录 `UserGuide.md` 是面向用户的指南

## 约定 {#conventions}

- 仓库采用 TDD 工作流——完整检查清单(红 → 绿 → 重构、门禁命令、提交规则)见 `AGENTS.md`。
- 许可证:MIT OR Apache-2.0 双许可证。
- 新增数据库后端 = 实现 `DbPool`/`DbConn`/`Dialect` + `BackendFactory` 并在 `backend/factory.rs` 注册——见[架构]({{< relref "architecture.zh.md" >}})。

## 延伸阅读 {#next}

- [架构]({{< relref "architecture.zh.md" >}})——后端 trait 与 feature 矩阵。
- [CLI 参考]({{< relref "cli-reference.zh.md" >}})——你可能要扩展的接口面。
