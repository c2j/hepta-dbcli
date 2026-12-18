// ─── delta-diff: table data comparison between two connections ────────
//
// CLI entry per design doc §二/§四: argument parsing (cmd.rs),
// connection-name resolution and the exit-code contract (§2.3).

use std::path::PathBuf;

use crate::audit::event::{
    read_only_session_for, ActionClass, AuditOutcome, Channel, ConnectionInfo, Decision, DraftEvent,
};
use crate::config;

pub(crate) mod api;
pub(crate) mod bucket_diff;
#[cfg(all(test, feature = "duckdb"))]
mod bucket_pull_live_tests;
pub(crate) mod checksum;
pub(crate) mod cmd;
pub(crate) mod engine;
pub(crate) mod export;
pub(crate) mod hash_diff;
pub(crate) mod hydrate;
pub(crate) mod iblt_diff;
pub(crate) mod join_diff;
pub(crate) mod keyed_diff;
pub(crate) mod metadata;
pub(crate) mod minus_diff;
pub(crate) mod naive_diff;
pub(crate) mod output;
pub(crate) mod pairing;
pub(crate) mod paths;
pub(crate) mod point_lookup;
#[cfg(all(test, feature = "duckdb"))]
mod point_lookup_live_tests;
pub(crate) mod progress;
pub(crate) mod recheck;
pub(crate) mod report;
pub(crate) mod rowdiff;
pub(crate) mod sample;
pub(crate) mod sql_patch;
pub(crate) mod strategy;

// ─── Exit codes (CI/CD contract, §2.3) ─────────────────────────────────

pub(crate) const EXIT_IDENTICAL: i32 = 0;
pub(crate) const EXIT_DIFF: i32 = 1;
pub(crate) const EXIT_ERROR: i32 = 2;

fn paired_side_keys(
    logical_keys: &[String],
    catalog_left_keys: &[String],
    catalog_right_keys: &[String],
    left_keys: Vec<String>,
    right_keys: Vec<String>,
) -> Result<(Vec<String>, Vec<String>), String> {
    if logical_keys.is_empty() && catalog_left_keys.is_empty() && catalog_right_keys.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    if left_keys.len() == logical_keys.len() && right_keys.len() == logical_keys.len() {
        return Ok((left_keys, right_keys));
    }
    Err(format!(
        "cannot establish 1:1 key correspondence; left key [{}], right key [{}]",
        catalog_left_keys.join(", "),
        catalog_right_keys.join(", ")
    ))
}

/// Record each side's catalog-physical names for `report.row_columns()` (key
/// columns first, then value columns). The report's own `key_columns` /
/// `value_columns` only carry the left plan's names; the SQL-patch renderer
/// needs the `--apply-to` side's physical casing or a right-side patch writes
/// the left side's identifiers into the right table (issue #116 review
/// round 2). Value columns follow the left plan's order, mapped to the right
/// side through the pairing; a column the pairing could not match keeps the
/// report name (the renderer quotes it as-is).
fn stamp_side_column_names(
    report: &mut report::DiffReport,
    ctx: &strategy::DiffContext,
    paired: &pairing::Pairing,
) {
    let row_columns = report.row_columns();
    let key_len = report.key_columns.len();
    let mut left_names = Vec::with_capacity(row_columns.len());
    let mut right_names = Vec::with_capacity(row_columns.len());
    for (i, name) in row_columns.iter().enumerate() {
        left_names.push(side_column_name(name, i, key_len, ctx, paired, true));
        right_names.push(side_column_name(name, i, key_len, ctx, paired, false));
    }
    report.left_column_names = Some(left_names);
    report.right_column_names = Some(right_names);
}

/// Position of `name` in `columns`: exact match wins; otherwise a unique
/// case-insensitive match. Mirrors `pairing::find_unique_ci` but returns
/// the index, which is the space `right_of_left` is indexed in.
fn unique_ci_position(columns: &[String], name: &str) -> Option<usize> {
    if let Some(pos) = columns.iter().position(|c| c == name) {
        return Some(pos);
    }
    let mut ci = columns
        .iter()
        .enumerate()
        .filter(|(_, c)| c.eq_ignore_ascii_case(name));
    match (ci.next(), ci.next()) {
        (Some((pos, _)), None) => Some(pos),
        _ => None,
    }
}

/// Physical name of one report column on the target side. Keys resolve
/// positionally through the side key lists; values are located by name in
/// the LEFT plan's compare columns — the full index space `right_of_left`
/// is indexed in — then mapped to the target side (directly for the left,
/// through the pairing for the right). `index - key_len` is NOT a valid
/// compare position: report value columns are compare-minus-key, a
/// different index space (issue #135). Falls back to a case-insensitive
/// lookup in the side's compare columns, then to the report name itself.
fn side_column_name(
    report_name: &str,
    index: usize,
    key_len: usize,
    ctx: &strategy::DiffContext,
    paired: &pairing::Pairing,
    target_is_left: bool,
) -> String {
    let left_compare_columns = &ctx.left.plan.compare_columns;
    let target_compare_columns = if target_is_left {
        left_compare_columns
    } else {
        &ctx.right.plan.compare_columns
    };
    let target_keys = ctx.side_key_columns(target_is_left);
    if index < key_len {
        // Key column: positional on this side, order matches the logical key.
        return target_keys
            .get(index)
            .cloned()
            .unwrap_or_else(|| report_name.to_string());
    }
    if let Some(pos) = unique_ci_position(left_compare_columns, report_name) {
        if target_is_left {
            // Report value names are left-plan compare names.
            return target_compare_columns
                .get(pos)
                .cloned()
                .unwrap_or_else(|| report_name.to_string());
        }
        // Right side: map the left compare position through the pairing.
        if let Some(right_index) = paired
            .right_of_left
            .get(pos)
            .and_then(|r| *r)
            .and_then(|index| target_compare_columns.get(index))
        {
            return right_index.clone();
        }
    }
    target_compare_columns
        .iter()
        .find(|c| c.eq_ignore_ascii_case(report_name))
        .cloned()
        .unwrap_or_else(|| report_name.to_string())
}

// ─── Entry Point ───────────────────────────────────────────────────────

pub(crate) async fn run(
    args: cmd::DeltaDiffArgs,
    config_path: Option<String>,
    audit: &crate::audit::AuditSession,
) -> i32 {
    if let Err(e) = args.validate() {
        eprintln!("error: {}", e);
        return EXIT_ERROR;
    }

    // URL 直连的一侧不查配置；两侧都是 URL 时连配置文件都不必存在。
    let needs_config = args.left_url.is_none() || args.right_url.is_none();
    let raw = if needs_config {
        match config::read_config(config_path.map(PathBuf::from)) {
            Ok(raw) => raw,
            Err(e) => {
                eprintln!("error: {}", e);
                return EXIT_ERROR;
            }
        }
    } else {
        config::McpRawConfig::empty()
    };

    let left = match resolve_side(&raw, args.left.as_deref(), args.left_url.as_deref()) {
        Ok(resolved) => resolved,
        Err(e) => {
            eprintln!("error: {}", e);
            return EXIT_ERROR;
        }
    };
    let right = match resolve_side(&raw, args.right.as_deref(), args.right_url.as_deref()) {
        Ok(resolved) => resolved,
        Err(e) => {
            eprintln!("error: {}", e);
            return EXIT_ERROR;
        }
    };

    let left_info = ConnectionInfo::from_url(
        &left.name,
        &left.connection_url,
        read_only_session_for(&left.connection_url),
    );
    let right_info = ConnectionInfo::from_url(
        &right.name,
        &right.connection_url,
        read_only_session_for(&right.connection_url),
    );
    let tables: Vec<String> = [args.left_table_name(), args.right_table_name()]
        .into_iter()
        .flatten()
        .map(str::to_string)
        .collect();
    let strategy = args.strategy.to_string();

    audit.record_best_effort(delta_diff_start_event(
        &left_info,
        &right_info,
        &tables,
        &strategy,
    ));

    let started = std::time::Instant::now();
    let code = if args.dry_run {
        dry_run_enhanced(&args, &left, &right).await
    } else {
        execute_diff(&args, &left, &right).await
    };
    let duration_ms = started.elapsed().as_millis() as u64;

    let outcome = if code == EXIT_ERROR {
        AuditOutcome::error(duration_ms, "delta_diff")
    } else {
        AuditOutcome::ok(duration_ms)
    };
    audit.record_best_effort(delta_diff_outcome_event(
        &left_info,
        &right_info,
        &tables,
        &strategy,
        outcome,
    ));

    code
}

// ─── Audit event builders (issue #57) ────────────────────────────────────

/// Action-specific context for a `delta_diff` event. The left side is the
/// event's `connection`; the right side, tables and strategy go into `detail`.
/// Diff rows are never included.
pub(crate) fn delta_diff_detail(
    right: &ConnectionInfo,
    tables: &[String],
    strategy: &str,
) -> serde_json::Value {
    serde_json::json!({
        "right": right,
        "tables": tables,
        "strategy": strategy,
    })
}

pub(crate) fn delta_diff_start_event(
    left: &ConnectionInfo,
    right: &ConnectionInfo,
    tables: &[String],
    strategy: &str,
) -> DraftEvent {
    DraftEvent::new(
        Channel::DeltaDiff,
        left.clone(),
        "delta_diff",
        ActionClass::Meta,
        Decision::Allow,
    )
    .with_detail(delta_diff_detail(right, tables, strategy))
}

pub(crate) fn delta_diff_outcome_event(
    left: &ConnectionInfo,
    right: &ConnectionInfo,
    tables: &[String],
    strategy: &str,
    outcome: AuditOutcome,
) -> DraftEvent {
    let decision = if outcome.ok {
        Decision::Allow
    } else {
        Decision::Error
    };
    DraftEvent::new(
        Channel::DeltaDiff,
        left.clone(),
        "delta_diff",
        ActionClass::Meta,
        decision,
    )
    .with_detail(delta_diff_detail(right, tables, strategy))
    .with_outcome(outcome)
}

// ─── dry-run 预检（§2.2/§12.2：仅元数据与键域探查，不执行比对）────────

async fn dry_run_enhanced(
    args: &cmd::DeltaDiffArgs,
    left: &config::ResolvedConnection,
    right: &config::ResolvedConnection,
) -> i32 {
    match dry_run_inner(args, left, right).await {
        Ok(text) => {
            println!("{text}");
            EXIT_IDENTICAL
        }
        Err(e) => {
            eprintln!("error: {}", e);
            EXIT_ERROR
        }
    }
}

async fn dry_run_inner(
    args: &cmd::DeltaDiffArgs,
    left: &config::ResolvedConnection,
    right: &config::ResolvedConnection,
) -> Result<String, String> {
    let registry = crate::create_registry();
    let (_lp, mut lconn) = connect_side(&registry, left).await?;
    let (_rp, mut rconn) = connect_side(&registry, right).await?;

    let lschema = side_schema(
        args.left_schema.as_deref().or(args.schema.as_deref()),
        left,
        &mut *lconn,
    )
    .await?;
    let rschema = side_schema(
        args.right_schema.as_deref().or(args.schema.as_deref()),
        right,
        &mut *rconn,
    )
    .await?;
    let ltable = args.left_table_name().ok_or("missing --table")?;
    let rtable = args.right_table_name().ok_or("missing --table")?;

    let lplan = metadata::build_table_plan(
        &mut *lconn,
        &lschema,
        ltable,
        &args.columns_list(),
        &args.key_list(),
        args.rtrim_char_columns,
        &args.exclude_columns_list(),
    )
    .await
    .map_err(|e| format!("left plan: {}", e))?;
    let rplan = metadata::build_table_plan(
        &mut *rconn,
        &rschema,
        rtable,
        &args.columns_list(),
        &args.key_list(),
        args.rtrim_char_columns,
        &args.exclude_columns_list(),
    )
    .await
    .map_err(|e| format!("right plan: {}", e))?;

    let routed = engine::route(args, left, right, &lplan, &rplan)?;
    let paired = pairing::pair_plans(&lplan, &rplan);
    let mut dry_run_warnings = routed.warnings.clone();
    if routed.strategy.name() == "minusdiff" {
        dry_run_warnings.push(
            "minusdiff checks capability and cell budget at execution; dry-run does not".into(),
        );
    }
    dry_run_warnings.extend(api::cross_db_column_type_warnings(
        &lplan,
        &rplan,
        &paired,
        args.rtrim_char_columns,
    ));
    let (left_key_columns, right_key_columns) = paired_side_keys(
        &routed.key_columns,
        &lplan.key_columns,
        &rplan.key_columns,
        paired.left_key_columns,
        paired.right_key_columns,
    )?;

    let (lminmax, rminmax) = if routed.key_columns.len() == 1
        && matches!(routed.strategy.name(), "hashdiff" | "iblt" | "joindiff")
    {
        (
            min_max(&mut *lconn, &lschema, ltable, &left_key_columns[0])
                .await
                .ok(),
            min_max(&mut *rconn, &rschema, rtable, &right_key_columns[0])
                .await
                .ok(),
        )
    } else {
        (None, None)
    };

    let mut out = String::new();
    out.push_str(&format!(
        "dry-run plan\n  strategy         : {}",
        routed.strategy.name()
    ));
    append_dry_run_warnings(&mut out, &dry_run_warnings);
    out.push_str(&format!(
        "\n  left             : {}.{} ({})\n  right            : {}.{} ({})",
        lschema, ltable, left.name, rschema, rtable, right.name
    ));
    if !routed.key_columns.is_empty() {
        out.push_str(&format!(
            "\n  key              : {}",
            format_dry_run_key(&routed.key_columns)
        ));
    }
    out.push_str(&format!(
        "\n  compare columns  : {} (left) / {} (right)",
        lplan.compare_columns.len(),
        rplan.compare_columns.len()
    ));
    if !lplan.warnings.is_empty() || !rplan.warnings.is_empty() {
        out.push_str(&format!(
            "\n  excluded columns : {}",
            lplan
                .warnings
                .iter()
                .chain(rplan.warnings.iter())
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    let strategy = routed.strategy.name();
    let minmax = match (lminmax, rminmax) {
        (Some(l), Some(r)) => Some((l.0.min(r.0), l.1.max(r.1))),
        _ => None,
    };
    out.push('\n');
    out.push_str(&format_key_domain_line(strategy, minmax));
    if matches!(strategy, "hashdiff" | "iblt" | "joindiff") && minmax.is_some() {
        let segments = args.threads * 8;
        out.push_str(&format!(
            "\n  first-pass segs  : {segments} (threads×8)\n  est. queries     : ≈{} (checksum) + bisect on diff segs",
            segments * 2
        ));
    }
    out.push_str(&format!(
        "\n  consistency      : {}\n  recheck          : {}\n  statement timeout: {}s\n  threads          : {}",
        args.consistency,
        args.recheck_effective(),
        args.statement_timeout,
        args.threads
    ));
    Ok(out)
}

async fn min_max(
    conn: &mut (dyn crate::backend::DbConn + Send),
    schema: &str,
    table: &str,
    key: &str,
) -> Result<(i64, i64), String> {
    let d = conn.dialect();
    // `key` arrives from paired_side_keys as the side's catalog-physical
    // name: quote without re-folding (issue #116).
    let k = d.quote_catalog_ident(key);
    let t = d.quote_table(Some(schema), table);
    let sql = format!("SELECT MIN({k}), MAX({k}) FROM {t}");
    let r = conn.query(&sql).await.map_err(|e| e.to_string())?;
    let row = r.rows.first().ok_or("no rows")?;
    let lo = row.first().and_then(|v| v.as_i64()).ok_or("no min")?;
    let hi = row.get(1).and_then(|v| v.as_i64()).ok_or("no max")?;
    Ok((lo, hi))
}

// ─── Strategy Execution ────────────────────────────────────────────────

async fn execute_diff(
    args: &cmd::DeltaDiffArgs,
    left: &config::ResolvedConnection,
    right: &config::ResolvedConnection,
) -> i32 {
    match execute_diff_inner(args, left, right).await {
        Ok(report) => {
            let exit = if report.has_diff() {
                EXIT_DIFF
            } else {
                EXIT_IDENTICAL
            };
            if let Err(e) = emit_report(args, &report) {
                eprintln!("error: failed to emit report: {}", e);
                return EXIT_ERROR;
            }
            exit
        }
        Err(e) => {
            eprintln!("error: {}", e);
            EXIT_ERROR
        }
    }
}

async fn execute_diff_inner(
    args: &cmd::DeltaDiffArgs,
    left: &config::ResolvedConnection,
    right: &config::ResolvedConnection,
) -> Result<report::DiffReport, String> {
    let registry = crate::create_registry();
    let timeout_ms = args.statement_timeout.saturating_mul(1000);

    // CLI --statement-timeout 必须覆盖连接池的 timeout_config：MySQL 池在每次
    // acquire 时执行 SET max_execution_time（pool.rs），worker 分片查询用的
    // 池化连接若沿用配置默认（30s），大分片会被 ERROR 3024 中断。
    let with_stmt_timeout = |side: &config::ResolvedConnection| {
        let mut s = side.clone();
        s.timeout_config.statement_timeout =
            Some(std::time::Duration::from_secs(args.statement_timeout));
        s
    };
    let left = &with_stmt_timeout(left);
    let right = &with_stmt_timeout(right);

    let (lpool, mut lconn) = connect_side(&registry, left).await?;
    let (rpool, mut rconn) = connect_side(&registry, right).await?;
    for conn in [&mut lconn, &mut rconn] {
        if let Some(sql) = conn.dialect().set_statement_timeout_sql(timeout_ms) {
            conn.query_drop(&sql).await.map_err(|e| e.to_string())?;
        }
    }

    let lschema = side_schema(
        args.left_schema.as_deref().or(args.schema.as_deref()),
        left,
        &mut *lconn,
    )
    .await?;
    let rschema = side_schema(
        args.right_schema.as_deref().or(args.schema.as_deref()),
        right,
        &mut *rconn,
    )
    .await?;
    let ltable = args.left_table_name().ok_or("missing --table")?;
    let rtable = args.right_table_name().ok_or("missing --table")?;
    let (summary_only_effective, summary_downgrade) =
        effective_summary_only(args.summary_only, args.export.as_deref());

    let api::Preflight {
        lplan,
        rplan,
        routed,
        paired,
        warnings,
    } = api::preflight(
        api::PreflightSide {
            conn: &mut *lconn,
            schema: &lschema,
            table: ltable,
            connection_url: &left.connection_url,
        },
        api::PreflightSide {
            conn: &mut *rconn,
            schema: &rschema,
            table: rtable,
            connection_url: &right.connection_url,
        },
        &args.columns_list(),
        &args.key_list(),
        api::PreflightRoute {
            strategy_hint: Some(args.strategy),
            summary_only: summary_only_effective,
        },
        args.rtrim_char_columns,
        &args.exclude_columns_list(),
    )
    .await?;
    let (left_key_columns, right_key_columns) = paired_side_keys(
        &routed.key_columns,
        &lplan.key_columns,
        &rplan.key_columns,
        paired.left_key_columns.clone(),
        paired.right_key_columns.clone(),
    )?;

    let (filter, incremental) = effective_filter(args);
    let mut warnings = warnings;
    warnings.extend(summary_downgrade);
    let checkpoint = match &args.checkpoint {
        Some(path) => {
            let cp = progress::CheckpointManager::open(path).map_err(|e| e.to_string())?;
            if cp.corrupted_lines > 0 {
                eprintln!(
                    "warning: checkpoint file had {} corrupted line(s), skipped",
                    cp.corrupted_lines
                );
            }
            Some(std::sync::Arc::new(tokio::sync::Mutex::new(cp)))
        }
        None => None,
    };

    let ctx = strategy::DiffContext {
        left: strategy::SideCtx {
            connection_name: left.name.clone(),
            schema: Some(lschema),
            table: ltable.to_string(),
            plan: lplan,
        },
        right: strategy::SideCtx {
            connection_name: right.name.clone(),
            schema: Some(rschema),
            table: rtable.to_string(),
            plan: rplan,
        },
        left_pool: lpool,
        right_pool: rpool,
        key_column: routed.key_column,
        key_columns: routed.key_columns,
        left_key_columns,
        right_key_columns,
        filter,
        incremental,
        bisection_factor: args.bisection_factor,
        bisection_threshold: args.bisection_threshold as u64,
        sample_limit: args.sample,
        threads: args.threads,
        consistency: match args.consistency {
            cmd::ConsistencyMode::Snapshot => strategy::ConsistencyMode::Snapshot,
            cmd::ConsistencyMode::None => strategy::ConsistencyMode::None,
        },
        recheck: args.recheck_effective(),
        route_warnings: warnings,
        checkpoint,
        iblt_capacity: iblt_diff::normalize_iblt_capacity(
            args.iblt_auto_capacity,
            args.iblt_capacity,
        ),
        fetch_all_threshold: args.fetch_all_threshold,
        naive_max_rows: args.naive_max_rows,
        strict: args.strict,
        summary_only: summary_only_effective,
        same_connection: left.connection_url == right.connection_url,
        scns: std::sync::OnceLock::new(),
        verbose: args.verbose,
        minus_max_cells: args.minus_max_cells,
    };

    let mut report = routed
        .strategy
        .diff(&mut *lconn, &mut *rconn, &ctx)
        .await
        .map_err(|e| e.to_string())?;

    if let Some(path) = &args.checkpoint {
        progress::finalize_path(path).map_err(|e| e.to_string())?;
    }

    let apply_right = matches!(args.apply_to, Some(cmd::ApplyTo::Right));
    let qconn = if apply_right { &rconn } else { &lconn };
    report.ident_quote = qconn.dialect().identifier_quote();
    report.ident_scheme = qconn.dialect().url_scheme().to_string();
    report.backslash_escape = qconn.dialect().url_scheme() == "mysql";
    stamp_side_column_names(&mut report, &ctx, &paired);

    let did_fetch =
        hydrate::post_diff_fetch(args, &mut report, &mut *lconn, &mut *rconn, &ctx).await?;
    if did_fetch && matches!(args.consistency, cmd::ConsistencyMode::Snapshot) {
        report
            .warnings
            .push("sample/export row fetch ran after snapshot commit".into());
    }
    // 直方图必须在 hydrate 之后计算：keyless 回查可能把 payload 从 HashCount
    // 翻成 Columns 并补全列名，先算会得到空直方图
    report.modified_columns = sample::compute_modified_columns(&report);
    if report.sample_diffs.len() > 100_000 {
        report.warnings.push(format!(
            "diff row count {} exceeds 100000; memory and export may be large",
            report.sample_diffs.len()
        ));
    }
    Ok(report)
}

async fn connect_side(
    registry: &crate::backend::factory::BackendRegistry,
    side: &config::ResolvedConnection,
) -> Result<
    (
        std::sync::Arc<dyn crate::backend::DbPool>,
        Box<dyn crate::backend::DbConn + Send>,
    ),
    String,
> {
    let scheme = side
        .connection_url
        .find("://")
        .map(|i| &side.connection_url[..i])
        .unwrap_or("mysql");
    let pool = registry
        .connect_with_fallback(
            scheme,
            &side.connection_url,
            Some(&side.timeout_config),
            false,
        )
        .await
        .map_err(|e| format!("connect '{}': {}", side.name, e))?;
    let conn = pool.acquire().await.map_err(|e| e.to_string())?;
    Ok((pool, conn))
}

/// schema 解析优先级：--left-schema/--schema > 连接默认库（MySQL 取 URL path；
/// GaussDB/Oracle 取会话 current_schema——其 URL dbname 是数据库而非元数据
/// schema，对应 §2.2 "覆盖连接默认库"语义）。
async fn side_schema(
    override_opt: Option<&str>,
    conn: &config::ResolvedConnection,
    db: &mut (dyn crate::backend::DbConn + Send),
) -> Result<String, String> {
    if let Some(s) = override_opt {
        return Ok(s.to_string());
    }
    side_schema_from_conn(db, &conn.connection_url, &conn.name).await
}

/// 无配置对象版本（api.rs/MCP 共用）。
pub(crate) async fn side_schema_from_conn(
    db: &mut (dyn crate::backend::DbConn + Send),
    url: &str,
    name: &str,
) -> Result<String, String> {
    match db.dialect().url_scheme() {
        "mysql" => Ok(default_schema_from_url(url).unwrap_or_else(|| name.to_string())),
        scheme => {
            let sql = match scheme {
                "oracle" => "SELECT SYS_CONTEXT('USERENV','CURRENT_SCHEMA') FROM dual",
                _ => "SELECT current_schema()",
            };
            let r = db.query(sql).await.map_err(|e| e.to_string())?;
            r.rows
                .first()
                .and_then(|row| row.first())
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .ok_or_else(|| "cannot determine current schema".to_string())
        }
    }
}

/// 有效过滤：--update-column/--update-since 转为增量规格（谓词在 spec 构建
/// 时按方言渲染，见 strategy::side_filter；与 --where 互斥由 clap 保证）。
fn effective_filter(args: &cmd::DeltaDiffArgs) -> (Option<String>, Option<(String, String)>) {
    if args.where_condition.is_some() {
        return (args.where_condition.clone(), None);
    }
    match (&args.update_column, &args.update_since) {
        (Some(col), since) => (
            None,
            Some((col.clone(), since.clone().unwrap_or_else(|| "1 day".into()))),
        ),
        _ => (None, None),
    }
}

/// `--summary-only` 与 `--export` 并存时忽略前者（issue #124 决策）：
/// 导出需要全量差异行，倾斜点查路径会跳过物化。返回 (生效值, 降级告警)。
pub(crate) fn effective_summary_only(
    summary_only: bool,
    export: Option<&str>,
) -> (bool, Option<String>) {
    if summary_only && export.is_some() {
        return (
            false,
            Some(
                "--summary-only ignored: --export takes precedence; \
                 all diff rows are materialized"
                    .to_string(),
            ),
        );
    }
    (summary_only, None)
}

fn default_schema_from_url(url: &str) -> Option<String> {
    if let Some(pos) = url.find("://") {
        let rest = &url[pos + 3..];
        let path = rest.split('/').nth(1)?;
        let db = path.split(['?', '#']).next()?;
        if !db.is_empty() {
            return Some(db.to_string());
        }
        return None;
    }
    url.split_whitespace()
        .find_map(|kv| kv.strip_prefix("dbname=").map(str::to_string))
}

fn emit_report(args: &cmd::DeltaDiffArgs, report: &report::DiffReport) -> Result<(), String> {
    let buf = render_stdout(args, report)?;
    match &args.output {
        Some(path) => std::fs::write(path, &buf).map_err(|e| e.to_string())?,
        None => {
            print!("{}", String::from_utf8_lossy(&buf));
        }
    }
    write_export(args, report)
}

fn write_export(args: &cmd::DeltaDiffArgs, report: &report::DiffReport) -> Result<(), String> {
    let Some(path) = &args.export else {
        return Ok(());
    };
    let fmt = cmd::infer_export_format(Some(path), args.export_format)?;
    let body = match fmt {
        cmd::ExportFormat::Sql => {
            let apply_to = args
                .apply_to
                .ok_or_else(|| "--export .sql requires --apply-to left|right".to_string())?;
            let (conn, schema, table) = match apply_to {
                cmd::ApplyTo::Left => (
                    report.left.connection.as_str(),
                    report.left.schema.as_deref(),
                    report.left.table.as_str(),
                ),
                cmd::ApplyTo::Right => (
                    report.right.connection.as_str(),
                    report.right.schema.as_deref(),
                    report.right.table.as_str(),
                ),
            };
            sql_patch::render_sql_patch(
                report,
                &sql_patch::SqlPatchOpts {
                    apply_to,
                    scheme: if report.ident_scheme.is_empty() {
                        "gaussdb"
                    } else {
                        report.ident_scheme.as_str()
                    },
                    quote: if report.ident_quote == '\0' {
                        '"'
                    } else {
                        report.ident_quote
                    },
                    backslash_escape: report.backslash_escape,
                    target_conn: conn,
                    target_schema: schema,
                    target_table: table,
                },
            )?
        }
        other => export::render_export(report, other, args.export_rows_effective())?,
    };
    std::fs::write(path, body).map_err(|e| e.to_string())
}

fn render_stdout(
    args: &cmd::DeltaDiffArgs,
    report: &report::DiffReport,
) -> Result<Vec<u8>, String> {
    let mut buf: Vec<u8> = Vec::new();
    match args.format {
        crate::cli::OutputFormat::Json => {
            let s = serde_json::to_string_pretty(report)
                .map_err(|e| format!("json serialize: {}", e))?;
            buf.extend_from_slice(s.as_bytes());
        }
        crate::cli::OutputFormat::Table => {
            let summary = output::summary_to_query_result(report);
            crate::cli::render_result(&summary, &mut buf, crate::cli::OutputFormat::Table)
                .map_err(|e| e.to_string())?;
            if !report.warnings.is_empty() {
                buf.extend_from_slice(
                    format!("warnings: {}\n", report.warnings.join("; ")).as_bytes(),
                );
            }
            if !args.summary_only && !report.sample_diffs.is_empty() {
                buf.push(b'\n');
                buf.extend_from_slice(
                    output::render_compact_sample(report, args.sample, args.wide, args.sample_mode)
                        .as_bytes(),
                );
            }
        }
        fmt => {
            let summary = output::summary_to_query_result(report);
            crate::cli::render_result(&summary, &mut buf, fmt).map_err(|e| e.to_string())?;
            if !report.warnings.is_empty() {
                buf.extend_from_slice(
                    format!("warnings: {}\n", report.warnings.join("; ")).as_bytes(),
                );
            }
            if !args.summary_only && !report.sample_diffs.is_empty() {
                buf.extend_from_slice(b"\nsample diffs:\n");
                let indices = sample::select_sample_indices(report, args.sample, args.sample_mode);
                let mut sampled = report.clone();
                sampled.sample_diffs = indices
                    .into_iter()
                    .map(|i| report.sample_diffs[i].clone())
                    .collect();
                let diffs = output::diffs_to_query_result(&sampled);
                crate::cli::render_result(&diffs, &mut buf, fmt).map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(buf)
}

/// 按名解析连接（风格对齐 main.rs handle_check_connection_cmd）；
/// 未命中时报错并列出可用连接名。
fn resolve_named(
    raw: &config::McpRawConfig,
    name: &str,
) -> Result<config::ResolvedConnection, String> {
    let target_conn = raw
        .connections
        .iter()
        .find(|c| c.name == name)
        .ok_or_else(|| {
            let available: Vec<&str> = raw.connections.iter().map(|c| c.name.as_str()).collect();
            format!(
                "connection '{}' not found\n  available: {:?}",
                name, available
            )
        })?;

    if raw.is_env_var {
        config::resolve_env_var_connection(target_conn.url.clone().unwrap_or_default())
    } else {
        config::resolve_single_connection(
            target_conn,
            raw.config_path.clone(),
            raw.base_timeout.as_ref(),
        )
    }
}

/// 解析一侧数据源：给了 URL 就直连（免配置），否则按连接名查配置。
/// validate() 已保证二者必居其一；这里对 URL 形态做最终校验。
fn resolve_side(
    raw: &config::McpRawConfig,
    name: Option<&str>,
    url: Option<&str>,
) -> Result<config::ResolvedConnection, String> {
    match (url, name) {
        (Some(u), _) => config::resolve_inline_url_connection_result(u),
        (None, Some(n)) => resolve_named(raw, n),
        (None, None) => {
            Err("missing side: specify --left/--right or --left-url/--right-url".to_string())
        }
    }
}

fn describe_side(
    conn: &config::ResolvedConnection,
    schema: Option<&str>,
    table: Option<&str>,
) -> String {
    let table = table.unwrap_or("<missing>");
    match schema {
        Some(s) => format!("{} ({}.{})", conn.name, s, table),
        None => format!("{} ({})", conn.name, table),
    }
}

fn format_name(fmt: crate::cli::OutputFormat) -> &'static str {
    match fmt {
        crate::cli::OutputFormat::Table => "table",
        crate::cli::OutputFormat::Json => "json",
        crate::cli::OutputFormat::Vertical => "vertical",
        crate::cli::OutputFormat::Csv => "csv",
    }
}

fn format_dry_run_key(key_columns: &[String]) -> String {
    key_columns.join(",")
}

fn append_dry_run_warnings(out: &mut String, warnings: &[String]) {
    if !warnings.is_empty() {
        out.push_str(&format!("\n  route warnings   : {}", warnings.join("; ")));
    }
}

fn format_key_domain_line(strategy: &str, minmax: Option<(i64, i64)>) -> String {
    match strategy {
        "keyeddiff" => "  key domain       : (not applicable — keyeddiff)".to_string(),
        "bucketdiff" => "  key domain       : (not applicable — bucketdiff)".to_string(),
        "naivediff" => "  key domain       : (not applicable — naivediff)".to_string(),
        "minusdiff" => "  key domain       : (not applicable — minusdiff)".to_string(),
        _ => match minmax {
            Some((lo, hi)) => format!("  key domain       : [{lo}, {hi}]"),
            None => "  key domain       : (unavailable)".to_string(),
        },
    }
}

#[cfg(test)]
mod resolve_side_tests {
    use super::{effective_summary_only, resolve_side};
    use crate::config;

    /// URL 提供的一侧直接生效，即使配置文件缺失/无连接也不查配置。
    #[test]
    fn url_side_resolves_without_touching_config() {
        let raw = config::McpRawConfig::empty();
        let resolved = resolve_side(&raw, None, Some("duckdb:///tmp/copy.duckdb"))
            .expect("url side should resolve");
        assert_eq!(resolved.connection_url, "duckdb:///tmp/copy.duckdb");
        assert_eq!(resolved.name, "inline-duckdb");
    }

    /// 缺配置时按名解析应报错（保持原行为），而不是 panic 或静默。
    #[test]
    fn named_side_reports_missing_connection() {
        let raw = config::McpRawConfig::empty();
        let err = resolve_side(&raw, Some("ghost"), None).expect_err("missing name must error");
        assert!(err.contains("ghost"), "unexpected error: {err}");
    }

    /// 混搭：URL 侧优先于名字侧各自解析。
    #[test]
    fn side_resolution_prefers_url_when_both_given() {
        let raw = config::McpRawConfig::empty();
        let resolved =
            resolve_side(&raw, Some("ghost"), Some("duckdb://:memory:")).expect("url wins");
        assert_eq!(resolved.connection_url, "duckdb://:memory:");
    }

    #[test]
    fn summary_only_ignored_when_export_present() {
        let (effective, warn) = effective_summary_only(true, Some("/tmp/out.csv"));
        assert!(!effective);
        let warn = warn.expect("downgrade warning");
        assert!(warn.contains("--summary-only ignored"), "{warn}");
        assert!(warn.contains("--export takes precedence"), "{warn}");
    }

    #[test]
    fn summary_only_kept_without_export() {
        let (effective, warn) = effective_summary_only(true, None);
        assert!(effective);
        assert!(warn.is_none());
    }

    #[test]
    fn summary_only_false_stays_false_with_export() {
        let (effective, warn) = effective_summary_only(false, Some("/tmp/out.csv"));
        assert!(!effective);
        assert!(warn.is_none());
    }
}

#[cfg(test)]
mod audit_event_tests {
    use super::{
        delta_diff_outcome_event, delta_diff_start_event, ActionClass, AuditOutcome, Channel,
        ConnectionInfo, Decision,
    };

    fn left() -> ConnectionInfo {
        ConnectionInfo::from_url("dev", "mysql://u:p@127.0.0.1:3306/testdb", true)
    }

    fn right() -> ConnectionInfo {
        ConnectionInfo::from_url(
            "prod",
            "oracle://scott:tiger@oracle.internal:1521/FREEPDB1",
            true,
        )
    }

    #[test]
    fn start_event_has_delta_diff_channel_action_and_decision() {
        let e = delta_diff_start_event(&left(), &right(), &["orders".into()], "hashdiff");
        assert_eq!(e.channel, Channel::DeltaDiff);
        assert_eq!(e.action, "delta_diff");
        assert_eq!(e.class, ActionClass::Meta);
        assert_eq!(e.decision, Decision::Allow);
        assert!(e.outcome.is_none());
    }

    #[test]
    fn start_event_records_left_connection_metadata() {
        let e = delta_diff_start_event(&left(), &right(), &["orders".into()], "hashdiff");
        assert_eq!(e.connection.name, "dev");
        assert_eq!(e.connection.driver, "mysql");
        assert_eq!(e.connection.host.as_deref(), Some("127.0.0.1"));
        assert_eq!(e.connection.port, Some(3306));
        assert_eq!(e.connection.database.as_deref(), Some("testdb"));
        assert!(e.connection.read_only_session);
    }

    #[test]
    fn start_event_records_right_connection_tables_and_strategy() {
        let e = delta_diff_start_event(&left(), &right(), &["orders".into()], "keyeddiff");
        assert!(e.sql.is_none(), "delta_diff has no SQL text");
        let v = e.detail.expect("detail");
        assert_eq!(v["right"]["name"], "prod");
        assert_eq!(v["right"]["driver"], "oracle");
        assert_eq!(v["right"]["database"], "FREEPDB1");
        assert_eq!(v["tables"], serde_json::json!(["orders"]));
        assert_eq!(v["strategy"], "keyeddiff");
    }

    #[test]
    fn events_carry_no_diff_row_data() {
        let tables = ["orders".to_string(), "items".to_string()];
        let start = delta_diff_start_event(&left(), &right(), &tables, "hashdiff");
        let outcome =
            delta_diff_outcome_event(&left(), &right(), &tables, "hashdiff", AuditOutcome::ok(42));

        let v = start.detail.as_ref().expect("start detail");
        assert!(v.get("rows").is_none(), "must not record row payloads");
        assert!(v.get("diffs").is_none(), "must not record diff rows");

        let o = outcome.outcome.as_ref().expect("outcome");
        assert!(o.ok);
        assert_eq!(o.duration_ms, 42);
        assert!(o.row_count.is_none());
        assert!(o.rows_affected.is_none());
    }

    #[test]
    fn error_outcome_is_not_ok_and_marks_decision_error() {
        let event = delta_diff_outcome_event(
            &left(),
            &right(),
            &["orders".into()],
            "auto",
            AuditOutcome::error(7, "delta_diff"),
        );
        assert_eq!(event.decision, Decision::Error);
        let o = event.outcome.expect("outcome");
        assert!(!o.ok);
        assert_eq!(o.duration_ms, 7);
        assert_eq!(o.error_kind.as_deref(), Some("delta_diff"));
    }
}

#[cfg(test)]
mod dry_run_format_tests {
    use super::{
        append_dry_run_warnings, format_dry_run_key, format_key_domain_line, paired_side_keys,
    };

    #[test]
    fn composite_keys_join_with_comma() {
        assert_eq!(format_dry_run_key(&["k1".into(), "k2".into()]), "k1,k2");
    }

    #[test]
    fn dry_run_output_includes_scale_skew_warning() {
        let mut out = "dry-run plan".to_string();
        append_dry_run_warnings(
            &mut out,
            &["column 'amount': NUMBER(16,2) (left) vs numeric (right) — declared numeric scale differs".into()],
        );
        assert!(out.contains("declared numeric scale differs"), "{out}");
    }

    #[test]
    fn dry_run_keyeddiff_key_domain_label() {
        assert_eq!(
            format_key_domain_line("keyeddiff", None),
            "  key domain       : (not applicable — keyeddiff)"
        );
    }

    #[test]
    fn dry_run_minusdiff_key_domain_is_not_applicable() {
        assert_eq!(
            format_key_domain_line("minusdiff", Some((1, 9))),
            "  key domain       : (not applicable — minusdiff)"
        );
        assert!(
            !format_key_domain_line("minusdiff", Some((1, 9))).contains("first-pass"),
            "minusdiff must not print a probed key domain"
        );
    }

    #[test]
    fn dry_run_shows_naivediff_strategy() {
        assert_eq!(
            format_key_domain_line("naivediff", None),
            "  key domain       : (not applicable — naivediff)"
        );
    }

    #[test]
    fn paired_side_keys_rejects_unresolved_correspondence() {
        let error = paired_side_keys(
            &["K_XWDM".into(), "SECURITY_ID".into()],
            &["K_XWDM".into(), "SECURITY_ID".into()],
            &["k_xwdm".into()],
            Vec::new(),
            Vec::new(),
        )
        .unwrap_err();

        assert!(error.contains("left key [K_XWDM, SECURITY_ID]"), "{error}");
        assert!(error.contains("right key [k_xwdm]"), "{error}");
    }
}

#[cfg(test)]
mod emit_tests {
    use super::*;
    use crate::delta_diff::report::*;
    use chrono::Utc;
    use clap::Parser;
    use serde_json::Value;

    #[derive(Parser)]
    struct TestCli {
        #[command(flatten)]
        args: cmd::DeltaDiffArgs,
    }

    fn parse(argv: &[&str]) -> cmd::DeltaDiffArgs {
        TestCli::try_parse_from(argv).unwrap().args
    }

    fn report_with_n_diffs(n: usize) -> DiffReport {
        let diffs = (0..n)
            .map(|i| DiffRow {
                key: Value::from(i as i64),
                left: Some(vec![Value::from(i as i64), Value::from("x")]),
                right: None,
                status: DiffStatus::MissingRight,
                confirmed: true,
            })
            .collect();
        DiffReport {
            started_at: Utc::now(),
            finished_at: Utc::now(),
            left: TableRef {
                connection: "l".into(),
                schema: None,
                table: "t".into(),
            },
            right: TableRef {
                connection: "r".into(),
                schema: None,
                table: "t".into(),
            },
            strategy: "keyeddiff".into(),
            consistency: "none".into(),
            hash_algorithm: "md5".into(),
            summary: DiffSummary {
                left_total: n as u64,
                right_total: 0,
                missing_left: 0,
                missing_right: n as u64,
                modified: 0,
                diff_rate: 1.0,
            },
            perf: PerfMetrics::default(),
            shards: vec![],
            sample_diffs: diffs,
            warnings: vec![],
            row_payload: RowPayload::Columns,
            key_columns: vec!["id".into()],
            value_columns: vec!["name".into()],
            column_data_types: vec![],
            ident_quote: '"',
            ident_scheme: String::new(),
            backslash_escape: false,
            modified_columns: None,
            left_column_names: None,
            right_column_names: None,
        }
    }

    #[test]
    fn json_stdout_includes_all_diffs_even_if_sample_is_2() {
        let args = parse(&[
            "delta-diff",
            "--left",
            "a",
            "--right",
            "b",
            "--table",
            "t",
            "--format",
            "json",
            "--sample",
            "2",
        ]);
        let buf = render_stdout(&args, &report_with_n_diffs(5)).unwrap();
        let v: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(v["sample_diffs"].as_array().unwrap().len(), 5);
    }

    fn mixed_status_report() -> report::DiffReport {
        // 5 行 MissingRight + 5 行 Modified(改 name)，列同 report_with_n_diffs
        let mut r = report_with_n_diffs(5);
        r.summary.missing_right = 5;
        r.summary.modified = 5;
        r.summary.diff_rate = 1.0;
        let mut rows: Vec<report::DiffRow> = r.sample_diffs.clone();
        for i in 5..10 {
            rows.push(report::DiffRow {
                key: Value::from(i),
                left: Some(vec![Value::from(i), Value::from("x")]),
                right: Some(vec![Value::from(i), Value::from("y")]),
                status: DiffStatus::Modified,
                confirmed: true,
            });
        }
        r.sample_diffs = rows;
        r
    }

    #[test]
    fn csv_stdout_diverse_sample_contains_both_statuses() {
        let args = parse(&[
            "delta-diff",
            "--left",
            "a",
            "--right",
            "b",
            "--table",
            "t",
            "--format",
            "csv",
            "--sample",
            "4",
        ]);
        let text = String::from_utf8(render_stdout(&args, &mixed_status_report()).unwrap())
            .expect("utf8 output");
        let sample = text
            .split("sample diffs:\n")
            .nth(1)
            .expect("sample section");
        let data: Vec<&str> = sample
            .lines()
            .filter(|l| l.contains("MissingRight") || l.contains("Modified"))
            .collect();
        assert_eq!(data.len(), 4, "{text}");
        assert!(
            data.iter().any(|l| l.contains("MissingRight")),
            "quota row present: {data:?}"
        );
        assert!(
            data.iter().any(|l| l.contains("Modified")),
            "Modified present: {data:?}"
        );
    }

    #[test]
    fn table_stdout_default_mode_label_diverse() {
        let args = parse(&[
            "delta-diff",
            "--left",
            "a",
            "--right",
            "b",
            "--table",
            "t",
            "--sample",
            "2",
        ]);
        let text =
            String::from_utf8(render_stdout(&args, &report_with_n_diffs(5)).unwrap()).unwrap();
        assert!(text.contains("sample diffs (2 of 5) [diverse]"), "{text}");
    }

    #[test]
    fn table_stdout_respects_sample() {
        let args = parse(&[
            "delta-diff",
            "--left",
            "a",
            "--right",
            "b",
            "--table",
            "t",
            "--sample",
            "2",
        ]);
        let text =
            String::from_utf8(render_stdout(&args, &report_with_n_diffs(5)).unwrap()).unwrap();
        assert!(text.contains("sample diffs (2 of 5)"), "{text}");
        assert!(!text.contains("String("), "{text}");
    }

    #[test]
    fn summary_only_omits_terminal_details_but_json_still_full() {
        let table = parse(&[
            "delta-diff",
            "--left",
            "a",
            "--right",
            "b",
            "--table",
            "t",
            "--summary-only",
        ]);
        let text =
            String::from_utf8(render_stdout(&table, &report_with_n_diffs(5)).unwrap()).unwrap();
        assert!(!text.contains("sample diffs"), "{text}");

        let json = parse(&[
            "delta-diff",
            "--left",
            "a",
            "--right",
            "b",
            "--table",
            "t",
            "--format",
            "json",
            "--summary-only",
            "--sample",
            "1",
        ]);
        let buf = render_stdout(&json, &report_with_n_diffs(5)).unwrap();
        let v: Value = serde_json::from_slice(&buf).unwrap();
        assert_eq!(v["sample_diffs"].as_array().unwrap().len(), 5);
    }

    #[test]
    fn csv_stdout_respects_sample() {
        let args = parse(&[
            "delta-diff",
            "--left",
            "a",
            "--right",
            "b",
            "--table",
            "t",
            "--format",
            "csv",
            "--sample",
            "2",
        ]);
        let text =
            String::from_utf8(render_stdout(&args, &report_with_n_diffs(5)).unwrap()).unwrap();
        let sample = text.split("sample diffs:\n").nth(1).unwrap_or("");
        let data_lines = sample
            .lines()
            .filter(|l| l.contains("MissingRight"))
            .count();
        assert_eq!(
            data_lines, 2,
            "csv stdout should honor --sample, got:\n{text}"
        );
    }

    #[test]
    fn export_csv_writes_all_rows_when_summary_only() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("hepta-dd-export-{}.csv", std::process::id()));
        let args = parse(&[
            "delta-diff",
            "--left",
            "a",
            "--right",
            "b",
            "--table",
            "t",
            "--summary-only",
            "--sample",
            "1",
            "--export",
            path.to_str().unwrap(),
        ]);
        write_export(&args, &report_with_n_diffs(5)).unwrap();
        let csv = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(csv.lines().count(), 6);
    }
}

#[cfg(test)]
mod side_column_name_tests {
    use super::*;
    use crate::backend::{DbConn, DbError, DbPool};
    use crate::delta_diff::metadata::TablePlan;
    use crate::delta_diff::report::{DiffReport, DiffSummary, PerfMetrics, RowPayload, TableRef};
    use crate::delta_diff::strategy::{ConsistencyMode, DiffContext, SideCtx};
    use chrono::Utc;

    fn plan(key: &str, compare: &[&str]) -> TablePlan {
        TablePlan {
            aux: Default::default(),
            key_unique: false,
            url_scheme: "mysql".into(),
            key_columns: vec![key.into()],
            compare_columns: compare.iter().map(|c| (*c).to_string()).collect(),
            norm_specs: vec![],
            warnings: vec![],
            key_specs: vec![],
        }
    }

    fn report(key_columns: &[&str], value_columns: &[&str]) -> DiffReport {
        DiffReport {
            started_at: Utc::now(),
            finished_at: Utc::now(),
            left: TableRef {
                connection: "l".into(),
                schema: None,
                table: "t".into(),
            },
            right: TableRef {
                connection: "r".into(),
                schema: None,
                table: "t".into(),
            },
            strategy: "keyeddiff".into(),
            consistency: "none".into(),
            hash_algorithm: "md5".into(),
            summary: DiffSummary::default(),
            perf: PerfMetrics::default(),
            shards: vec![],
            sample_diffs: vec![],
            warnings: vec![],
            row_payload: RowPayload::Columns,
            key_columns: key_columns.iter().map(|c| (*c).to_string()).collect(),
            value_columns: value_columns.iter().map(|c| (*c).to_string()).collect(),
            column_data_types: vec![],
            modified_columns: None,
            left_column_names: None,
            right_column_names: None,
            ident_quote: '"',
            ident_scheme: String::new(),
            backslash_escape: false,
        }
    }

    fn side(name: &str, plan: TablePlan) -> SideCtx {
        SideCtx {
            connection_name: name.into(),
            schema: None,
            table: "t".into(),
            plan,
        }
    }

    fn dummy_pool() -> std::sync::Arc<dyn DbPool> {
        struct P;
        #[async_trait::async_trait]
        impl DbPool for P {
            async fn acquire(&self) -> Result<Box<dyn DbConn + Send>, DbError> {
                Err(DbError::unsupported("dummy"))
            }
        }
        std::sync::Arc::new(P)
    }

    fn ctx(
        left: TablePlan,
        right: TablePlan,
        left_keys: &[&str],
        right_keys: &[&str],
    ) -> DiffContext {
        DiffContext {
            left: side("l", left),
            right: side("r", right),
            left_pool: dummy_pool(),
            right_pool: dummy_pool(),
            key_column: "id".into(),
            key_columns: vec!["id".into()],
            left_key_columns: left_keys.iter().map(|c| (*c).to_string()).collect(),
            right_key_columns: right_keys.iter().map(|c| (*c).to_string()).collect(),
            filter: None,
            incremental: None,
            bisection_factor: 32,
            bisection_threshold: 16384,
            sample_limit: 1000,
            threads: 4,
            consistency: ConsistencyMode::None,
            recheck: false,
            route_warnings: vec![],
            checkpoint: None,
            iblt_capacity: 65536,
            fetch_all_threshold: 4096,
            naive_max_rows: 4096,
            strict: false,
            summary_only: false,
            same_connection: false,
            scns: std::sync::OnceLock::new(),
            verbose: false,
            minus_max_cells: crate::delta_diff::cmd::DEFAULT_MINUS_MAX_CELLS,
        }
    }

    /// Key column sits mid-table (compare order b, id, amt), not first:
    /// report value columns are compare-minus-key, a different index space
    /// than the full compare_columns that `right_of_left` indexes.
    #[test]
    fn side_column_names_follow_compare_positions_when_key_is_not_first() {
        let left_plan = plan("id", &["b", "id", "amt"]);
        let right_plan = plan("ID", &["AMT", "B", "ID"]);
        let paired = pairing::pair_plans(&left_plan, &right_plan);
        // compare [b,id,amt] minus key id -> values [b, amt]; row = [id, b, amt]
        let mut report = report(&["id"], &["b", "amt"]);
        let ctx = ctx(left_plan, right_plan, &["id"], &["ID"]);

        stamp_side_column_names(&mut report, &ctx, &paired);

        assert_eq!(
            report.left_column_names.as_deref(),
            Some(&["id".to_string(), "b".to_string(), "amt".to_string()][..]),
            "left names must resolve through the left compare positions"
        );
        assert_eq!(
            report.right_column_names.as_deref(),
            Some(&["ID".to_string(), "B".to_string(), "AMT".to_string()][..]),
            "right names must map left compare positions through right_of_left"
        );
    }
}
