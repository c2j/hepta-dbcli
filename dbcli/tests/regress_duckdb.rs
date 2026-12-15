// DuckDB regression test suite (embedded — no external service required).
// Run: cargo test --features "duckdb,integration" --test regress_duckdb

#[cfg(all(feature = "integration", feature = "duckdb"))]
mod common;

#[cfg(all(feature = "integration", feature = "duckdb"))]
mod tests {
    use crate::common::assert_columns;
    use polar_mysql::backend::duckdb::DuckDbFactory;
    use polar_mysql::backend::{BackendFactory, DbPool};
    use serde_json::json;
    use std::sync::Arc;

    const TABLE: &str = "regress_duck";

    async fn file_pool(path: &std::path::Path, query: &str) -> Result<Arc<dyn DbPool>, String> {
        let url = format!("duckdb://{}{query}", path.to_string_lossy());
        DuckDbFactory
            .connect(&url, None)
            .await
            .map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn duckdb_file_roundtrip_and_metadata() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("regress.duckdb");

        // Pools never create files — bootstrap the database directly.
        {
            let boot = duckdb::Connection::open(&path).expect("bootstrap create");
            boot.execute_batch(&format!(
                "CREATE TABLE {TABLE} (id BIGINT PRIMARY KEY, name VARCHAR, amount DECIMAL(10,2), active BOOLEAN, created_at TIMESTAMP)"
            ))
            .expect("bootstrap table");
        }

        let pool = file_pool(&path, "")
            .await
            .unwrap_or_else(|e| panic!("connect failed: {e}"));

        // CLI mode is not read-only: data can be inserted.
        {
            let mut conn = pool.acquire().await.expect("acquire");
            conn.query_drop(&format!(
                "INSERT INTO {TABLE} VALUES (1, 'alice', 99.99, true, TIMESTAMP '2024-01-02 03:04:05'), \
                 (2, 'bob', 50.00, false, TIMESTAMP '2024-06-01 12:00:00')"
            ))
            .await
            .expect("insert");
        }

        {
            let mut conn = pool.acquire().await.expect("acquire 2");
            let r = conn
                .query(&format!(
                    "SELECT id, name, amount, active, created_at FROM {TABLE} ORDER BY id"
                ))
                .await
                .expect("select");
            assert_columns(
                &r.columns,
                &["id", "name", "amount", "active", "created_at"],
            );
            assert_eq!(r.row_count, 2);
            assert_eq!(r.rows[0][0], json!(1));
            assert_eq!(r.rows[0][1], json!("alice"));
            assert_eq!(r.rows[0][2], json!(99.99));
            assert_eq!(r.rows[0][3], json!(true));
            assert_eq!(r.rows[0][4], json!("2024-01-02 03:04:05"));

            let tables_sql = conn.dialect().list_tables().to_string();
            let tables = conn.query(&tables_sql).await.expect("list_tables");
            let name_pos = tables
                .columns
                .iter()
                .position(|c| c == "table_name")
                .expect("table_name column");
            assert!(
                tables.rows.iter().any(|row| row[name_pos] == json!(TABLE)),
                "{TABLE} must be listed: {:?}",
                tables.rows
            );

            let cols_sql = conn.dialect().table_columns().to_string();
            let cols = conn
                .exec(&cols_sql, &[json!("main"), json!(TABLE)])
                .await
                .expect("table_columns");
            assert_columns(
                &cols.columns,
                &[
                    "column_name",
                    "data_type",
                    "nullable",
                    "default_value",
                    "ordinal_position",
                    "comment",
                    "column_key",
                ],
            );
            assert_eq!(cols.row_count, 5, "5 columns expected");

            let idx_sql = conn.dialect().table_indexes().to_string();
            let idx = conn
                .exec(&idx_sql, &[json!("main"), json!(TABLE)])
                .await
                .expect("table_indexes");
            assert_columns(
                &idx.columns,
                &[
                    "index_name",
                    "is_unique",
                    "is_primary",
                    "columns",
                    "index_type",
                ],
            );
        }
    }

    #[tokio::test]
    async fn duckdb_read_only_mode_enforced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ro.duckdb");

        // Pools never create files — bootstrap the database directly.
        {
            let boot = duckdb::Connection::open(&path).expect("bootstrap create");
            boot.execute_batch(&format!("CREATE TABLE {TABLE} (id INTEGER)"))
                .expect("bootstrap table");
        }

        let ro = file_pool(&path, "?mode=ro").await.expect("ro pool");
        let mut conn = ro.acquire().await.expect("ro acquire");
        assert!(
            conn.query(&format!("SELECT COUNT(*) FROM {TABLE}"))
                .await
                .is_ok(),
            "reads must work in ro mode"
        );
        let write = conn
            .query_drop(&format!("INSERT INTO {TABLE} VALUES (1)"))
            .await;
        assert!(write.is_err(), "writes must fail in ro mode");
    }

    #[tokio::test]
    async fn duckdb_missing_file_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nope.duckdb");
        let result = file_pool(&path, "").await;
        match result {
            Ok(_) => panic!("missing file must fail to connect"),
            Err(e) => assert!(e.contains("not found"), "{e}"),
        }
        assert!(!path.exists(), "must not create the file");
    }

    #[tokio::test]
    async fn duckdb_memory_database() {
        let pool = DuckDbFactory
            .connect("duckdb://:memory:", None)
            .await
            .expect("memory pool");
        let mut conn = pool.acquire().await.expect("acquire");
        let r = conn
            .query("SELECT 1 + 1 AS two, 'duck' AS who")
            .await
            .expect("query");
        assert_eq!(r.rows[0][0], json!(2));
        assert_eq!(r.rows[0][1], json!("duck"));
    }

    #[tokio::test]
    async fn duckdb_execute_write_reports_rows_affected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("write.duckdb");
        {
            let boot = duckdb::Connection::open(&path).expect("bootstrap create");
            boot.execute_batch(&format!("CREATE TABLE {TABLE} (id BIGINT)"))
                .expect("bootstrap table");
        }

        let pool = file_pool(&path, "")
            .await
            .unwrap_or_else(|e| panic!("connect failed: {e}"));
        let mut conn = pool.acquire().await.expect("acquire");

        let inserted = conn
            .execute_write(&format!("INSERT INTO {TABLE} VALUES (1), (2), (3)"))
            .await
            .expect("insert");
        assert_eq!(
            inserted.rows_affected,
            Some(3),
            "a data change must report the affected rows (issue #58 D6)"
        );
        assert!(
            inserted.columns.is_empty() && inserted.rows.is_empty(),
            "a data change returns no result set"
        );

        let deleted = conn
            .execute_write(&format!("DELETE FROM {TABLE} WHERE id <= 2"))
            .await
            .expect("delete");
        assert_eq!(deleted.rows_affected, Some(2));
    }

    #[tokio::test]
    async fn duckdb_execute_write_is_refused_in_read_only_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("ro_write.duckdb");
        {
            let boot = duckdb::Connection::open(&path).expect("bootstrap create");
            boot.execute_batch(&format!("CREATE TABLE {TABLE} (id BIGINT)"))
                .expect("bootstrap table");
        }

        let ro = file_pool(&path, "?mode=ro").await.expect("ro pool");
        let mut conn = ro.acquire().await.expect("ro acquire");
        let write = conn
            .execute_write(&format!("INSERT INTO {TABLE} VALUES (1)"))
            .await;
        assert!(
            write.is_err(),
            "the driver-level ?mode=ro guard must also cover execute_write"
        );
        assert_eq!(
            conn.query(&format!("SELECT COUNT(*) FROM {TABLE}"))
                .await
                .expect("read still works")
                .rows[0][0],
            json!(0)
        );
    }

    // ── Issue #135: SQL-patch column names must track the compare-column
    // positions, not value_index = report_index - key_len ──
    //
    // orders(id, user_id, status, amount, updated_at) with key=id. Before the
    // fix, stamp_side_column_names shifted every value column one slot left
    // (the key occupies compare_columns[0]), so the exported patch wrote
    // "id"/"user_id"/... onto the wrong identifiers — e.g. the INSERT column
    // list contained "id" twice and dropped "updated_at".

    const ORDERS_DDL: &str = "CREATE TABLE orders (id INTEGER PRIMARY KEY, \
         user_id INTEGER, status VARCHAR, amount DECIMAL(10,2), updated_at TIMESTAMP)";

    fn delta_diff_patch_command(
        home: &std::path::Path,
        left_url: &str,
        right_url: &str,
        patch_path: &std::path::Path,
    ) -> std::process::Command {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_hepta_dbcli"));
        cmd.env("HOME", home).env_remove("HEPTA_DBCLI_URL").args([
            "delta-diff",
            "--left-url",
            left_url,
            "--right-url",
            right_url,
            "--table",
            "orders",
            "--key",
            "id",
            "--strategy",
            "keyeddiff",
            "--consistency",
            "none",
            "--export",
            patch_path.to_str().expect("patch path utf8"),
            "--apply-to",
            "right",
        ]);
        cmd
    }

    #[tokio::test]
    async fn delta_diff_sql_patch_aligns_column_names_with_row_payload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let left_path = dir.path().join("left.duckdb");
        let right_path = dir.path().join("right.duckdb");
        {
            let boot = duckdb::Connection::open(&left_path).expect("bootstrap left");
            boot.execute_batch(&format!(
                "{ORDERS_DDL};
                 INSERT INTO orders VALUES
                   (1, 100, 'new',    10.50, TIMESTAMP '2024-01-01 10:00:00'),
                   (2, 200, 'paid',   20.00, TIMESTAMP '2024-01-02 10:00:00'),
                   (3, 300, 'new',    30.00, TIMESTAMP '2024-01-03 10:00:00');"
            ))
            .expect("left fixture");
        }
        {
            let boot = duckdb::Connection::open(&right_path).expect("bootstrap right");
            boot.execute_batch(&format!(
                "{ORDERS_DDL};
                 INSERT INTO orders VALUES
                   (1, 101, 'paid',   11.25, TIMESTAMP '2024-01-01 11:00:00'),
                   (3, 300, 'new',    30.00, TIMESTAMP '2024-01-03 10:00:00'),
                   (4, 400, 'new',    40.00, TIMESTAMP '2024-01-04 10:00:00');"
            ))
            .expect("right fixture");
        }

        let patch_path = dir.path().join("patch.sql");
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).expect("home dir");
        let left_url = format!("duckdb://{}", left_path.display());
        let right_url = format!("duckdb://{}", right_path.display());
        let out = delta_diff_patch_command(&home, &left_url, &right_url, &patch_path)
            .output()
            .expect("spawn delta-diff");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(1),
            "diff expected exit 1\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );

        // 差异计算本身正确：1 Modified (id=1) + 1 MissingRight (id=2) +
        // 1 MissingLeft (id=4)。错位只发生在导出配对。
        for (key, want) in [
            ("missing_left", "1"),
            ("missing_right", "1"),
            ("modified", "1"),
        ] {
            assert!(
                stdout.lines().any(|l| {
                    let tokens: Vec<&str> = l.split_whitespace().collect();
                    tokens.contains(&key) && tokens.contains(&want)
                }),
                "summary must report {key}={want}\nstdout:\n{stdout}"
            );
        }

        let sql = std::fs::read_to_string(&patch_path).expect("patch.sql written");

        // INSERT (MissingRight id=2 → into right): column list must be the
        // five physical names exactly once each, values aligned by position.
        let inserts: Vec<&str> = sql
            .lines()
            .filter(|l| l.starts_with("INSERT INTO"))
            .collect();
        assert_eq!(inserts.len(), 1, "{sql}");
        assert!(
            inserts[0].contains(
                "INSERT INTO \"main\".\"orders\" \
                 (\"id\", \"user_id\", \"status\", \"amount\", \"updated_at\")"
            ),
            "insert column list must not duplicate or drop columns: {}",
            inserts[0]
        );
        assert!(
            inserts[0].contains("VALUES (2, 200, 'paid', 20, '2024-01-02 10:00:00')"),
            "insert values must align with the column list: {}",
            inserts[0]
        );

        // UPDATE (Modified id=1 → right takes left values): each SET pairs
        // the right-side column name with the left-side value of matching
        // type — no shifted identifiers.
        let update = sql
            .lines()
            .find(|l| l.starts_with("UPDATE"))
            .expect("update statement");
        for want in [
            "\"user_id\" = 100",
            "\"status\" = 'new'",
            "\"amount\" = 10.5",
            "\"updated_at\" = '2024-01-01 10:00:00'",
            "WHERE \"id\" = 1",
        ] {
            assert!(update.contains(want), "missing `{want}` in: {update}");
        }
        for banned in [
            "\"status\" = 100",
            "\"amount\" = 'new'",
            "\"user_id\" = 'new'",
        ] {
            assert!(
                !update.contains(banned),
                "column/value type misalignment `{banned}` in: {update}"
            );
        }

        // DELETE (MissingLeft id=4 → delete from right).
        assert!(
            sql.lines()
                .any(|l| l.starts_with("DELETE FROM \"main\".\"orders\" WHERE \"id\" = 4;")),
            "{sql}"
        );
    }
}
