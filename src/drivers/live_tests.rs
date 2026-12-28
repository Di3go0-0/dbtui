//! Tests that talk to a real server. They are `#[ignore]`d and skip unless
//! the matching environment variable is set, so a plain `cargo test` never
//! needs a database:
//!
//! ```text
//! DBTUI_TEST_POSTGRES=host:port:user:password:database \
//! DBTUI_TEST_MYSQL=host:port:user:password:database \
//! DBTUI_TEST_MSSQL=host:port:user:password:database \
//!     cargo test live_ -- --ignored --nocapture
//! ```
//!
//! The password is everything between the third colon and the last one, so
//! it may itself contain colons — these tests are how connecting with
//! awkward passwords is checked.

use tokio::sync::mpsc;

use crate::core::DatabaseAdapter;
use crate::core::error::DbResult;
use crate::core::models::{ConnectionConfig, DatabaseType, QueryResult, QueryTarget};
use crate::drivers::create_adapter;

/// Parse `host:port:user:password:database` from the environment.
fn config_from_env(var: &str, db_type: DatabaseType) -> Option<ConnectionConfig> {
    let spec = std::env::var(var).ok()?;
    let (host, rest) = spec.split_once(':')?;
    let (port, rest) = rest.split_once(':')?;
    let (username, rest) = rest.split_once(':')?;
    let (password, database) = rest.rsplit_once(':')?;
    Some(ConnectionConfig {
        name: "live".to_string(),
        db_type,
        host: host.to_string(),
        port: port.parse().ok()?,
        username: username.to_string(),
        password: password.to_string(),
        database: Some(database.to_string()).filter(|d| !d.is_empty()),
        group: "Default".to_string(),
    })
}

async fn connect(var: &str, db_type: DatabaseType) -> Option<Box<dyn DatabaseAdapter>> {
    let config = config_from_env(var, db_type)?;
    match create_adapter(&config).await {
        Ok(adapter) => Some(adapter),
        Err(e) => panic!("connecting with {var}: {e}"),
    }
}

/// Run `sql` through the streaming entry point, the way a script tab does.
async fn stream(
    adapter: &dyn DatabaseAdapter,
    sql: &str,
    schema: Option<&str>,
) -> DbResult<QueryResult> {
    let has_catalogs = matches!(
        adapter.db_type(),
        DatabaseType::PostgreSQL | DatabaseType::SqlServer
    );
    let target = schema.map_or_else(QueryTarget::default, |s| {
        QueryTarget::from_schema(s, has_catalogs)
    });
    stream_at(adapter, sql, &target).await
}

async fn stream_at(
    adapter: &dyn DatabaseAdapter,
    sql: &str,
    target: &QueryTarget,
) -> DbResult<QueryResult> {
    let (tx, mut rx) = mpsc::channel(4);
    let run = adapter.execute_streaming_at(sql, target, tx);
    let collect = async {
        let mut result = QueryResult {
            columns: vec![],
            rows: vec![],
            elapsed: None,
        };
        while let Some(batch) = rx.recv().await {
            let batch = batch?;
            result.columns = batch.columns;
            result.rows.extend(batch.rows);
        }
        Ok::<_, crate::core::error::DbError>(result)
    };
    let (ran, collected) = tokio::join!(run, collect);
    ran?;
    collected
}

async fn run(adapter: &dyn DatabaseAdapter, sql: &str) -> QueryResult {
    match stream(adapter, sql, None).await {
        Ok(result) => result,
        Err(e) => panic!("{sql}\n  failed: {e}"),
    }
}

fn cell(result: &QueryResult, row: usize, col: usize) -> &str {
    &result.rows[row][col]
}

#[tokio::test]
#[ignore = "needs DBTUI_TEST_POSTGRES"]
async fn live_postgres() {
    let Some(adapter) = connect("DBTUI_TEST_POSTGRES", DatabaseType::PostgreSQL).await else {
        return;
    };
    let db = adapter.as_ref();

    run(db, "DROP SCHEMA IF EXISTS dbtui_live CASCADE").await;
    run(db, "CREATE SCHEMA dbtui_live").await;
    run(
        db,
        "CREATE TABLE dbtui_live.users (id int PRIMARY KEY, name text NOT NULL)",
    )
    .await;
    run(
        db,
        "CREATE TABLE dbtui_live.roles (id int PRIMARY KEY, label text)",
    )
    .await;
    run(
        db,
        "CREATE TABLE dbtui_live.user_roles (\
           user_id int REFERENCES dbtui_live.users (id), \
           role_id int REFERENCES dbtui_live.roles (id), \
           PRIMARY KEY (user_id, role_id))",
    )
    .await;

    // DML reports a count; RETURNING and friends report rows.
    let inserted = run(
        db,
        "INSERT INTO dbtui_live.users VALUES (1, 'ana'), (2, 'José')",
    )
    .await;
    assert!(cell(&inserted, 0, 0).contains("2 row"), "{inserted:?}");
    let returning = run(
        db,
        "INSERT INTO dbtui_live.users VALUES (3, 'zoe') RETURNING id, name",
    )
    .await;
    assert_eq!(returning.columns, ["id", "name"]);
    assert_eq!(returning.rows, [["3", "zoe"]]);

    // A row-returning statement that writes must persist its write.
    let deleted = run(
        db,
        "WITH d AS (DELETE FROM dbtui_live.users WHERE id = 3 RETURNING *) SELECT * FROM d",
    )
    .await;
    assert_eq!(deleted.rows.len(), 1);
    let count = run(db, "SELECT count(*) FROM dbtui_live.users").await;
    assert_eq!(
        cell(&count, 0, 0),
        "2",
        "the DELETE inside the CTE was rolled back"
    );

    // An empty result still has headers.
    let empty = run(db, "SELECT id, name FROM dbtui_live.users WHERE false").await;
    assert_eq!(empty.columns, ["id", "name"]);
    assert!(empty.rows.is_empty());

    // Statements that are not SELECT/WITH but return rows.
    let explain = run(db, "EXPLAIN SELECT * FROM dbtui_live.users").await;
    assert!(!explain.rows.is_empty(), "{explain:?}");
    let show = run(db, "SHOW server_version").await;
    assert_eq!(show.rows.len(), 1);
    let values = run(db, "VALUES (1, 'a'), (2, 'b')").await;
    assert_eq!(values.rows.len(), 2);

    // Per-script schema applies to queries and to DML alike.
    let scoped = stream(db, "SELECT name FROM users ORDER BY id", Some("dbtui_live"))
        .await
        .expect("unqualified name resolves through the script schema");
    assert_eq!(scoped.rows, [["ana"], ["José"]]);
    stream(
        db,
        "UPDATE users SET name = 'Ana' WHERE id = 1",
        Some("dbtui_live"),
    )
    .await
    .expect("DML honours the script schema");
    let renamed = run(db, "SELECT name FROM dbtui_live.users WHERE id = 1").await;
    assert_eq!(cell(&renamed, 0, 0), "Ana");

    // Statements PostgreSQL refuses inside a transaction block.
    run(db, "VACUUM dbtui_live.users").await;

    // Values that used to panic, vanish or lose precision.
    let odd = run(
        db,
        "SELECT 'infinity'::timestamptz, '-infinity'::date, \
                '2024-01-02 03:04:05.678901'::timestamp, \
                '-1 hour 30 minutes'::interval, 1.50::numeric(10,2), \
                'NaN'::numeric, 1.5::real, ARRAY[1,2,3], \
                '{\"a\": 1}'::jsonb, NULL::int, true, \
                'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid",
    )
    .await;
    println!("postgres values: {:?}", odd.rows[0]);
    assert_eq!(cell(&odd, 0, 0), "infinity");
    assert_eq!(cell(&odd, 0, 1), "-infinity");
    assert_eq!(cell(&odd, 0, 2), "2024-01-02 03:04:05.678901");
    assert_eq!(cell(&odd, 0, 3), "-00:30:00");
    assert_eq!(cell(&odd, 0, 4), "1.50");
    assert_eq!(cell(&odd, 0, 5), "NaN");
    assert_eq!(cell(&odd, 0, 6), "1.5");
    assert_eq!(cell(&odd, 0, 9), "NULL");
    assert_eq!(cell(&odd, 0, 11), "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11");

    // The server's error position reaches the caller, in statement lines.
    let err = stream(db, "SELECT *\nFROM dbtui_live.users\nWHERE nope = 1", None)
        .await
        .expect_err("unknown column");
    let position = err.position().expect("PostgreSQL reports a position");
    println!("postgres error: {err} at {position:?}");
    assert_eq!((position.line, position.col), (3, Some(7)));

    // Metadata.
    let columns = db
        .get_columns("dbtui_live", "user_roles")
        .await
        .expect("columns");
    let names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["user_id", "role_id"], "one row per column");
    assert!(columns.iter().all(|c| c.is_primary_key));
    assert!(
        columns.iter().all(|c| c.data_type == "integer"),
        "{columns:?}"
    );
    let typed = db
        .get_columns("dbtui_live", "users")
        .await
        .expect("users columns");
    println!("postgres users columns: {typed:?}");
    assert_eq!(typed[1].data_type, "text");
    assert!(!typed[1].nullable, "NOT NULL is reported");
    let fks = db
        .get_foreign_keys("dbtui_live", "user_roles")
        .await
        .expect("foreign keys");
    println!("postgres fks: {fks:?}");
    assert_eq!(fks.len(), 2);
    assert!(fks.iter().all(|fk| fk.table_name == "user_roles"));
    let schema_fks = db
        .get_schema_foreign_keys("dbtui_live")
        .await
        .expect("schema foreign keys");
    assert_eq!(schema_fks, fks, "the schema has no other foreign keys");
    let ddl = db
        .get_table_ddl("dbtui_live", "user_roles")
        .await
        .expect("ddl");
    println!("postgres ddl:\n{ddl}");
    assert!(
        ddl.contains("integer") && !ddl.contains("integer("),
        "{ddl}"
    );

    // Catalog level: the server's databases, each reached through its own
    // pool, with schemas named `database.schema`.
    let database = std::env::var("DBTUI_TEST_POSTGRES")
        .ok()
        .and_then(|spec| spec.rsplit_once(':').map(|(_, d)| d.to_string()))
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| "postgres".to_string());
    let catalogs = db.get_catalogs().await.expect("catalogs");
    println!("postgres catalogs: {catalogs:?}");
    assert!(catalogs.iter().any(|c| c.name == database), "{catalogs:?}");
    let schemas = db
        .get_schemas_in(&database)
        .await
        .expect("schemas of the connected database");
    assert!(
        schemas.iter().any(|s| s.name == "dbtui_live"),
        "{schemas:?}"
    );
    let qualified = format!("{database}.dbtui_live");
    let tables = db.get_tables(&qualified).await.expect("tables via catalog");
    assert!(tables.iter().any(|t| t.name == "user_roles"), "{tables:?}");
    let qualified_fks = db
        .get_schema_foreign_keys(&qualified)
        .await
        .expect("foreign keys via catalog");
    assert_eq!(qualified_fks.len(), fks.len());
    assert!(
        qualified_fks
            .iter()
            .all(|fk| fk.referenced_schema == qualified),
        "referenced schemas carry the database: {qualified_fks:?}"
    );
    let counted = stream(db, "SELECT count(*) FROM user_roles", Some(&qualified))
        .await
        .expect("query in a qualified schema");
    assert_eq!(counted.rows.len(), 1);
    if let Some(other) = catalogs.iter().find(|c| c.name != database) {
        let schemas = db
            .get_schemas_in(&other.name)
            .await
            .expect("schemas of another database");
        println!("postgres {} schemas: {schemas:?}", other.name);
        assert!(schemas.iter().any(|s| s.name == "public"), "{schemas:?}");
        let tables = db
            .get_tables(&format!("{}.public", other.name))
            .await
            .expect("tables of another database");
        println!("postgres {}.public has {} tables", other.name, tables.len());
        let there = db
            .execute_for_schema(
                "SELECT current_database()::text",
                &format!("{}.public", other.name),
            )
            .await
            .expect("statement routed to another database");
        assert_eq!(there.rows[0][0], other.name, "ran on the other database");
    }

    run(db, "DROP SCHEMA dbtui_live CASCADE").await;
}

#[tokio::test]
#[ignore = "needs DBTUI_TEST_MYSQL"]
async fn live_mysql() {
    let Some(adapter) = connect("DBTUI_TEST_MYSQL", DatabaseType::MySQL).await else {
        return;
    };
    let db = adapter.as_ref();

    run(db, "DROP DATABASE IF EXISTS dbtui_live").await;
    run(db, "CREATE DATABASE dbtui_live").await;
    run(
        db,
        "CREATE TABLE dbtui_live.t (\
           id INT UNSIGNED PRIMARY KEY, f FLOAT, d DOUBLE, y YEAR, tm TIME, \
           dt DATETIME(6), dec_col DECIMAL(10,2), flag TINYINT(1), bits BIT(4), \
           big BIGINT UNSIGNED, bin VARBINARY(4), doc JSON, note VARCHAR(40))",
    )
    .await;

    let inserted = run(
        db,
        "INSERT INTO dbtui_live.t VALUES \
           (1, 1.5, 2.25, 2024, '48:00:00', '2024-01-02 03:04:05.678901', 12.30, 5, b'1010', \
            18446744073709551615, x'DEADBEEF', '{\"a\": 1}', 'José'), \
           (2, NULL, NULL, NULL, '-01:30:00', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
    )
    .await;
    assert!(cell(&inserted, 0, 0).contains("2 row"), "{inserted:?}");

    let rows = run(db, "SELECT * FROM dbtui_live.t ORDER BY id").await;
    println!("mysql row 1: {:?}", rows.rows[0]);
    println!("mysql row 2: {:?}", rows.rows[1]);
    assert_eq!(rows.columns.len(), 13);
    assert_eq!(cell(&rows, 0, 0), "1");
    assert_eq!(
        cell(&rows, 0, 1),
        "1.5",
        "FLOAT used to panic the query task"
    );
    assert_eq!(cell(&rows, 0, 2), "2.25");
    assert_eq!(cell(&rows, 0, 3), "2024");
    assert_eq!(cell(&rows, 0, 4), "48:00:00");
    assert_eq!(cell(&rows, 0, 5), "2024-01-02 03:04:05.678901");
    assert_eq!(cell(&rows, 0, 6), "12.30");
    assert_eq!(cell(&rows, 0, 7), "5");
    assert_eq!(cell(&rows, 0, 9), "18446744073709551615");
    assert_eq!(cell(&rows, 0, 12), "José");
    assert_eq!(cell(&rows, 1, 1), "NULL");
    assert_eq!(cell(&rows, 1, 4), "-01:30:00");

    // Text stays text whatever its collation; binary is hex.
    run(
        db,
        "CREATE TABLE dbtui_live.b (a VARCHAR(9) COLLATE utf8mb4_bin, \
           c VARBINARY(9), d TEXT COLLATE utf8mb4_bin, e BLOB, f CHAR(3) COLLATE utf8mb4_bin)",
    )
    .await;
    run(
        db,
        "INSERT INTO dbtui_live.b VALUES ('José', 'ab', 'tx', 'cd', 'xyz')",
    )
    .await;
    let mixed = run(db, "SELECT * FROM dbtui_live.b").await;
    assert_eq!(mixed.rows, [["José", "0x6162", "tx", "0x6364", "xyz"]]);
    run(db, "DROP TABLE dbtui_live.b").await;

    // A script's database, and `USE`, stay where they belong.
    let here = stream(db, "SELECT DATABASE()", Some("dbtui_live"))
        .await
        .expect("in the script's database");
    assert_eq!(here.rows, [["dbtui_live"]]);
    stream(db, "SELECT id FROM t", Some("dbtui_live"))
        .await
        .expect("a bare table of the script's database");
    let before = run(db, "SELECT DATABASE()").await.rows;
    run(db, "USE dbtui_live").await;
    for _ in 0..5 {
        assert_eq!(run(db, "SELECT DATABASE()").await.rows, before);
    }

    // An empty result still has headers.
    let empty = run(db, "SELECT id, note FROM dbtui_live.t WHERE 1 = 0").await;
    assert_eq!(empty.columns, ["id", "note"]);
    assert!(empty.rows.is_empty());

    // Row-returning statements that are not SELECT.
    let show = run(db, "SHOW TABLES FROM dbtui_live").await;
    assert_eq!(show.rows, [["t"]]);
    let describe = run(db, "DESCRIBE dbtui_live.t").await;
    assert_eq!(describe.rows.len(), 13);
    let explain = run(db, "EXPLAIN SELECT * FROM dbtui_live.t").await;
    assert!(!explain.rows.is_empty());

    // Statements the prepared-statement protocol refuses.
    run(
        db,
        "CREATE PROCEDURE dbtui_live.list_ids() BEGIN SELECT id FROM dbtui_live.t ORDER BY id; END",
    )
    .await;
    let called = run(db, "CALL dbtui_live.list_ids()").await;
    assert_eq!(called.rows, [["1"], ["2"]]);

    // DML is committed.
    let updated = run(db, "UPDATE dbtui_live.t SET note = 'x' WHERE id = 2").await;
    assert!(cell(&updated, 0, 0).contains("1 row"), "{updated:?}");
    let note = run(db, "SELECT note FROM dbtui_live.t WHERE id = 2").await;
    assert_eq!(cell(&note, 0, 0), "x");

    // The server's error line reaches the caller.
    let err = stream(db, "SELECT *\nFROM dbtui_live.t\nWHERE (", None)
        .await
        .expect_err("syntax error");
    println!("mysql error: {err} at {:?}", err.position());
    assert_eq!(err.position().map(|p| p.line), Some(3));

    // Metadata still works through the prepared path.
    let columns = db.get_columns("dbtui_live", "t").await.expect("columns");
    assert_eq!(columns.len(), 13);
    assert!(columns[0].is_primary_key);
    let ddl = db.get_table_ddl("dbtui_live", "t").await.expect("ddl");
    assert!(ddl.contains("CREATE TABLE"), "{ddl}");
    assert!(!db.get_schemas().await.expect("schemas").is_empty());
    assert_eq!(db.get_tables("dbtui_live").await.expect("tables").len(), 1);
    assert_eq!(
        db.get_procedures("dbtui_live").await.expect("procs").len(),
        1
    );
    db.get_views("sys").await.expect("views");
    db.get_functions("sys").await.expect("functions");
    db.get_indexes("dbtui_live").await.expect("indexes");
    db.get_triggers("sys").await.expect("triggers");
    db.get_events("dbtui_live").await.expect("events");
    db.get_source_code("dbtui_live", "list_ids", "PROCEDURE")
        .await
        .expect("source");

    run(db, "DROP DATABASE dbtui_live").await;
}

#[tokio::test]
#[ignore = "needs DBTUI_TEST_MSSQL"]
async fn live_mssql() {
    let Some(adapter) = connect("DBTUI_TEST_MSSQL", DatabaseType::SqlServer).await else {
        return;
    };
    let db = adapter.as_ref();
    let own = db
        .current_database()
        .expect("the server names the database");

    for (name, word) in [("dbtui live a", "from a"), ("dbtui_live_b", "from b")] {
        run(db, &format!("DROP DATABASE IF EXISTS [{name}]")).await;
        run(db, &format!("CREATE DATABASE [{name}]")).await;
        run(
            db,
            &format!(
                "CREATE TABLE [{name}].dbo.notes (id int PRIMARY KEY, word nvarchar(20) NULL)"
            ),
        )
        .await;
        run(
            db,
            &format!("INSERT INTO [{name}].dbo.notes VALUES (1, N'{word}')"),
        )
        .await;
    }
    let (a, b) = (Some("dbtui live a.dbo"), Some("dbtui_live_b.dbo"));

    // The script's database decides what an unqualified name means, one
    // script after the other on the same connection.
    for _ in 0..3 {
        for (schema, word) in [(a, "from a"), (b, "from b")] {
            let rows = stream(db, "SELECT word FROM notes", schema)
                .await
                .expect("unqualified name resolves in the script's database");
            assert_eq!(rows.rows, [[word]]);
        }
        stream(db, "SELECT word FROM notes", None)
            .await
            .expect_err("the connection's own database has no such table");
    }

    // Any database is reachable by its three-part name.
    let both = run(
        db,
        "SELECT a.word, b.word FROM [dbtui live a].dbo.notes a \
         JOIN dbtui_live_b..notes b ON a.id = b.id",
    )
    .await;
    assert_eq!(both.rows, [["from a", "from b"]]);

    // `USE` works within a script, shows its rows, and never leaks.
    for script in [
        "USE dbtui_live_b; SELECT word FROM notes",
        "USE dbtui_live_b\nSELECT word FROM notes",
        "USE dbtui_live_b\nGO\nSELECT word FROM notes\nGO",
        "DECLARE @x int = 1; USE dbtui_live_b; SELECT word FROM notes",
    ] {
        let rows = run(db, script).await;
        assert_eq!(rows.rows, [["from b"]], "{script}");
        for _ in 0..5 {
            let here = run(db, "SELECT DB_NAME()").await;
            assert_eq!(cell(&here, 0, 0), own, "leaked by {script}");
        }
    }

    // Options do not leak either, and what follows them is shown.
    let one = run(db, "SET ROWCOUNT 1; SELECT name FROM sys.databases").await;
    assert_eq!(one.rows.len(), 1);
    run(db, "SET ROWCOUNT 1\nGO\nSELECT 1").await;
    for _ in 0..5 {
        let all = run(db, "SELECT name FROM sys.databases").await;
        assert!(all.rows.len() > 1, "SET ROWCOUNT leaked");
    }

    // A transaction left open is reported and rolled back.
    let err = stream(
        db,
        "BEGIN TRAN; UPDATE notes SET word = 'lost'; SELECT 1",
        b,
    )
    .await
    .expect_err("open transaction");
    assert!(err.to_string().contains("transaction open"), "{err}");
    let rows = stream(db, "SELECT word FROM notes", b)
        .await
        .expect("select");
    assert_eq!(rows.rows, [["from b"]]);
    stream(
        db,
        "BEGIN TRAN; UPDATE notes SET word = 'kept'; COMMIT; SELECT 1",
        b,
    )
    .await
    .expect("closed transaction");

    // DML counts, rows of a later statement, MERGE with its semicolon.
    let updated = stream(db, "UPDATE notes SET word = 'x'", b)
        .await
        .expect("dml");
    assert!(cell(&updated, 0, 0).contains("1 row"), "{updated:?}");
    let inserted = stream(
        db,
        "INSERT INTO notes VALUES (2, N'José'); SELECT word FROM notes WHERE id = 2",
        b,
    )
    .await
    .expect("insert and select");
    assert_eq!(inserted.rows, [["José"]]);
    stream(
        db,
        "MERGE notes AS t USING (SELECT 2 AS id) s ON t.id = s.id \
         WHEN MATCHED THEN DELETE;",
        b,
    )
    .await
    .expect("merge");

    // Errors land on their line of the script, batches included.
    let err = stream(db, "SELECT 1\nGO\n\nSELECT 1 FROM nope", b)
        .await
        .expect_err("unknown table");
    println!("mssql error: {err} at {:?}", err.position());
    assert_eq!(err.position().map(|p| p.line), Some(4));

    // Modules compile in their own database, again and again.
    let source = "CREATE PROCEDURE dbo.say AS SELECT word FROM notes";
    db.execute_for_schema(source, "dbtui_live_b.dbo")
        .await
        .expect("create procedure");
    let stored = db
        .get_source_code("dbtui_live_b.dbo", "say", "PROCEDURE")
        .await
        .expect("source");
    assert!(stored.starts_with("CREATE OR ALTER PROCEDURE"), "{stored}");
    db.execute_for_schema(&stored, "dbtui_live_b.dbo")
        .await
        .expect("recompile");
    let said = stream(db, "EXEC say", b).await.expect("exec");
    assert_eq!(said.rows, [["x"]]);
    db.execute_for_schema("DROP PROCEDURE [dbo].[say]", "dbtui_live_b.dbo")
        .await
        .expect("drop");

    // A schema other than the login's default: its objects go by their bare
    // name, next to the reachable ones of dbo.
    stream(db, "CREATE SCHEMA crm", b).await.expect("schema");
    let crm = Some("dbtui_live_b.crm");
    stream(db, "CREATE TABLE clients (id int, note_id int)", crm)
        .await
        .expect("created in crm");
    stream(db, "CREATE VIEW v AS SELECT id FROM clients", crm)
        .await
        .expect("a view of crm reads crm");
    stream(db, "CREATE PROC p AS SELECT id FROM clients", crm)
        .await
        .expect("a procedure of crm reads crm");
    stream(
        db,
        "INSERT INTO clients VALUES (7, 1)\nGO\nUPDATE c SET id = 8 FROM clients c",
        crm,
    )
    .await
    .expect("dml in crm");
    for sql in [
        "SELECT c.id FROM clients c JOIN notes n ON n.id = c.note_id",
        "WITH x AS (SELECT id FROM clients) SELECT * FROM x",
        "SELECT id FROM v",
        "EXEC p",
    ] {
        let rows = stream(db, sql, crm).await.expect(sql);
        assert_eq!(rows.rows, [["8"]], "{sql}");
    }
    let err = stream(db, "SELECT 1 FROM clients", b)
        .await
        .expect_err("clients is crm's, not dbo's");
    println!("mssql: {err}");
    let in_database = stream_at(
        db,
        "SELECT id FROM crm.clients",
        &QueryTarget::database("dbtui_live_b"),
    )
    .await
    .expect("a database target takes schema.table");
    assert_eq!(in_database.rows, [["8"]]);

    // Metadata.
    let catalogs = db.get_catalogs().await.expect("catalogs");
    assert!(catalogs.iter().any(|c| c.name == "dbtui live a"));
    let schemas = db.get_schemas_in("dbtui live a").await.expect("schemas");
    assert!(schemas.iter().any(|s| s.name == "dbo"), "{schemas:?}");
    // Schemas other than dbo, and their objects, are read from inside the
    // database they belong to, not through `[db].sys.*` from the login's own.
    let schemas = db.get_schemas_in("dbtui_live_b").await.expect("schemas");
    assert!(schemas.iter().any(|s| s.name == "crm"), "{schemas:?}");
    let tables = db.get_tables("dbtui_live_b.crm").await.expect("tables");
    assert!(tables.iter().any(|t| t.name == "clients"), "{tables:?}");
    let views = db.get_views("dbtui_live_b.crm").await.expect("views");
    assert!(views.iter().any(|v| v.name == "v"), "{views:?}");
    let columns = db
        .get_columns("dbtui live a.dbo", "notes")
        .await
        .expect("columns");
    assert_eq!(columns.len(), 2);
    assert!(columns[0].is_primary_key);

    // A database nobody can open is reported by name, not by a hang.
    let err = stream(db, "SELECT 1", Some("no_such_db.dbo"))
        .await
        .expect_err("unknown database");
    println!("mssql unknown database: {err}");

    // The per-database sessions are idle; dropping needs them gone.
    for name in ["dbtui live a", "dbtui_live_b"] {
        run(
            db,
            &format!("ALTER DATABASE [{name}] SET SINGLE_USER WITH ROLLBACK IMMEDIATE"),
        )
        .await;
        run(db, &format!("DROP DATABASE [{name}]")).await;
    }
}
