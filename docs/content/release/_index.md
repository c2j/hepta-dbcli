---
title: Releases
linkTitle: Releases
description: How hepta-dbcli is versioned and released.
weight: 200
---

## Releases {#releases}

hepta-dbcli versions live in the workspace `Cargo.toml` (`[workspace.package] version`, currently **0.5.15**) and are tagged on GitHub. Release notes and pre-built archives are published on the [releases page](https://github.com/c2j/hepta-dbcli/releases).

## Installing {#installing}

Pre-built binaries for Linux (x86_64, arm64) and Windows (x86_64) are attached to each release; the default feature set (Oracle + GaussDB + synth) is included from **0.5.0**. macOS users build from source:

```bash
git clone https://github.com/c2j/hepta-dbcli.git
cd hepta-dbcli
cargo build --release -p polar-mysql   # binary: target/release/hepta_dbcli
```

Optional features: `duckdb` adds the embedded DuckDB backend (compiles bundled C++ — first build takes several minutes); omit `synth` with `--no-default-features --features "oracle-rs,oracle,gaussdb"`. See [Architecture]({{< relref "/docs/architecture.md" >}}).
