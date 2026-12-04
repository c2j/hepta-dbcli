---
title: 发布
linkTitle: 发布
description: hepta-dbcli 的版本与发布方式。
weight: 200
---

## 发布 {#releases}

hepta-dbcli 的版本号在 workspace `Cargo.toml` 的 `[workspace.package] version`(当前 **0.5.15**),GitHub tag 与版本对应。发布说明与预编译归档发布在 [releases 页面](https://github.com/c2j/hepta-dbcli/releases)。

## 安装 {#installing}

每个 release 附带 Linux(x86_64、arm64)与 Windows(x86_64)预编译二进制;默认 feature 集(Oracle + GaussDB + synth)自 **0.5.0** 起包含在内。macOS 用户从源码构建:

```bash
git clone https://github.com/c2j/hepta-dbcli.git
cd hepta-dbcli
cargo build --release -p polar-mysql   # 产物:target/release/hepta_dbcli
```

可选 feature:`duckdb` 增加内嵌 DuckDB 后端(编译捆绑的 C++,首次构建需数分钟);省略 synth 用 `--no-default-features --features "oracle-rs,oracle,gaussdb"`。详见[架构]({{< relref "/docs/architecture.zh.md" >}})。
