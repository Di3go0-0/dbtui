//! SQL Server driver, built on tiberius (TDS 7.3+).
//!
//! Targets the currently supported server versions — SQL Server 2016 through
//! 2022 and Azure SQL Database — so metadata comes from the `sys.*` catalog
//! views rather than `INFORMATION_SCHEMA`, which is a lossy ANSI shim on SQL
//! Server (no filtered indexes, no computed-column flags, no sequences).
//!
//! A connection reaches every database of its server. Both the metadata of
//! another database and the user statements that target one run on that
//! database's own pool: unqualified names, `CREATE PROCEDURE` and the like
//! only work from inside, and catalog views read through three-part names
//! (`[db].sys.schemas`) can hide schemas the same login sees from inside.

use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use tiberius::{AuthMethod, Config, Row, ToSql};
use tokio::sync::{Mutex, mpsc};

use crate::core::DatabaseAdapter;
use crate::core::adapter::QueryBatch;
use crate::core::error::{DbError, DbResult};
use crate::core::models::*;
use crate::drivers::mssql::ddl::{bracket, build_table_ddl, create_or_alter};
use crate::drivers::mssql::exec;
use crate::drivers::mssql::pool::MssqlPool;
use crate::drivers::sink::{RowSink, empty_result};

/// Schemas SQL Server creates in every database; hiding them keeps the tree
/// showing only what a user actually authored.
const SYSTEM_SCHEMAS: &str = "'sys','INFORMATION_SCHEMA','guest','db_owner',\
     'db_accessadmin','db_securityadmin','db_ddladmin','db_backupoperator',\
     'db_datareader','db_datawriter','db_denydatareader','db_denydatawriter'";

pub struct MssqlAdapter {
    /// The connection's own database.
    pool: Arc<MssqlPool>,
    /// How `pool` was opened; other databases are opened the same way.
    config: Config,
    /// Pools of the other databases, opened the first time a statement
    /// targets one.
    pools: Mutex<HashMap<String, Arc<MssqlPool>>>,
}

impl MssqlAdapter {
    pub async fn connect(
        host: &str,
        port: u16,
        database: Option<&str>,
        username: &str,
        password: &str,
    ) -> DbResult<Self> {
        let mut config = Config::new();
        config.host(host);
        config.port(port);
        config.authentication(AuthMethod::sql_server(username, password));
        if let Some(db) = database.filter(|d| !d.is_empty()) {
            config.database(db);
        }
        config.application_name("dbtui");
        // SQL Server ships with a self-signed certificate and every mainstream
        // client (SSMS, DBeaver, sqlcmd -C) trusts it by default, so requiring
        // a verifiable chain here would reject nearly every real server. The
        // transport is still encrypted; only the certificate is unverified.
        config.trust_cert();

        let pool = MssqlPool::connect(config.clone()).await?;
        Ok(Self {
            pool,
            config,
            pools: Mutex::new(HashMap::new()),
        })
    }

    /// The pool a statement aimed at `schema` runs on: `database.schema` goes
    /// to that database's pool, a bare name to the connection's own.
    async fn pool_for(&self, schema: &str) -> DbResult<Arc<MssqlPool>> {
        self.pool_of(split_qualified(schema).0).await
    }

    /// The pool of one database, or the connection's own.
    async fn pool_of(&self, database: Option<&str>) -> DbResult<Arc<MssqlPool>> {
        let catalog = match database {
            Some(catalog) if !catalog.eq_ignore_ascii_case(&self.pool.database) => catalog,
            _ => return Ok(Arc::clone(&self.pool)),
        };
        if let Some(pool) = self.pools.lock().await.get(catalog) {
            return Ok(Arc::clone(pool));
        }
        // Opened without holding the lock, so a slow login does not stall
        // statements aimed at databases that are already open.
        let mut config = self.config.clone();
        config.database(catalog);
        let pool = MssqlPool::connect(config).await?;
        let mut pools = self.pools.lock().await;
        Ok(Arc::clone(pools.entry(catalog.to_string()).or_insert(pool)))
    }

    /// Where the catalog queries of one database run, and the prefix their
    /// `{p}` placeholders expand to.
    ///
    /// Each database's metadata is read from inside that database, on its own
    /// pool, the way SSMS or DBeaver do. Three-part names from the
    /// connection's own database (`[db].sys.schemas` run from `master`) were
    /// the first approach, but on real servers they came back with only the
    /// schemas the login can see from outside — `dbo` and nothing in it —
    /// while the same login connected to the database saw every schema.
    /// When the database cannot be opened directly the three-part form is
    /// still tried, so the tree degrades instead of failing.
    async fn catalog_target(&self, catalog: Option<&str>) -> (Arc<MssqlPool>, String) {
        match self.pool_of(catalog).await {
            Ok(pool) => (pool, String::new()),
            Err(_) => (Arc::clone(&self.pool), catalog_prefix(catalog)),
        }
    }

    /// Run a catalog query `template` in `catalog` (or the connection's own
    /// database), expanding `{p}` as [`Self::catalog_target`] decides.
    async fn fetch_in(
        &self,
        catalog: Option<&str>,
        template: &str,
        params: &[&dyn ToSql],
    ) -> DbResult<Vec<Row>> {
        let (pool, prefix) = self.catalog_target(catalog).await;
        let sql = template.replace("{p}", &prefix);
        fetch_on(&pool, &sql, params).await
    }

    /// Run a parameterized catalog query on the connection's own database.
    async fn fetch(&self, sql: &str, params: &[&dyn ToSql]) -> DbResult<Vec<Row>> {
        fetch_on(&self.pool, sql, params).await
    }

    /// Fetch a single-column list of object names for one schema.
    ///
    /// `template` is SQL where `{p}` marks each catalog-qualified reference;
    /// it expands to nothing when the query runs inside the database `schema`
    /// names, and to `[database].` only on the fallback path.
    async fn fetch_names(&self, template: &str, schema: &str) -> DbResult<Vec<String>> {
        let (catalog, schema) = split_qualified(schema);
        let rows = self.fetch_in(catalog, template, &[&schema]).await?;
        Ok(rows.iter().map(|r| text(r, 0)).collect())
    }

    /// List the non-system schemas of one database, or of the connection's own.
    async fn schemas_of(&self, catalog: Option<&str>) -> DbResult<Vec<Schema>> {
        let template = format!(
            "SELECT s.name FROM {{p}}sys.schemas s \
             WHERE s.name NOT IN ({SYSTEM_SCHEMAS}) ORDER BY s.name"
        );
        let rows = self.fetch_in(catalog, &template, &[]).await?;
        Ok(rows.iter().map(|r| Schema { name: text(r, 0) }).collect())
    }

    /// Run a two-parameter catalog query for one schema-qualified object.
    async fn fetch_object(&self, template: &str, schema: &str, object: &str) -> DbResult<Vec<Row>> {
        let (catalog, schema) = split_qualified(schema);
        self.fetch_in(catalog, template, &[&schema, &object]).await
    }

    /// Foreign keys of `table`, or of the whole schema when `table` is None.
    async fn foreign_keys(
        &self,
        schema: &str,
        table: Option<&str>,
    ) -> DbResult<Vec<ForeignKeyInfo>> {
        let (catalog, schema) = split_qualified(schema);
        let rows = self
            .fetch_in(catalog, FOREIGN_KEYS_SQL, &[&schema, &table])
            .await?;
        // Referenced schemas come back bare; name them the way the explorer
        // names the schema asked about, so the two compare equal.
        let qualify = |name: String| match catalog {
            Some(db) => format!("{db}.{name}"),
            None => name,
        };
        Ok(rows
            .iter()
            .map(|r| ForeignKeyInfo {
                constraint_name: text(r, 0),
                table_name: text(r, 1),
                column_name: text(r, 2),
                referenced_schema: qualify(text(r, 3)),
                referenced_table: text(r, 4),
                referenced_column: text(r, 5),
            })
            .collect())
    }
}

/// Run a parameterized catalog query on `pool` and collect its first result
/// set. A connection whose query failed is discarded rather than reused.
async fn fetch_on(pool: &Arc<MssqlPool>, sql: &str, params: &[&dyn ToSql]) -> DbResult<Vec<Row>> {
    let mut pooled = pool.get().await?;
    let result = async {
        let client = pooled.client()?;
        let stream = client
            .query(sql, params)
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        stream
            .into_first_result()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))
    }
    .await;

    match result {
        Ok(rows) => Ok(rows),
        Err(e) => {
            pooled.discard();
            Err(e)
        }
    }
}

/// Read column `idx` as an owned String, treating NULL as empty.
fn text(row: &Row, idx: usize) -> String {
    row.get::<&str, _>(idx).unwrap_or_default().to_string()
}

/// Split a `database.schema` argument into its parts.
///
/// The sidebar qualifies schema names with their database once a connection
/// reports catalogs, so a single connection can read every database on the
/// server. A bare name (no dot) targets whatever database the connection
/// itself opened.
///
/// The split is on the *last* dot: a database name may contain dots
/// (`Company.Sales`), and the sidebar appends the schema after it.
fn split_qualified(schema: &str) -> (Option<&str>, &str) {
    match schema.rsplit_once('.') {
        Some((catalog, schema)) if !catalog.is_empty() && !schema.is_empty() => {
            (Some(catalog), schema)
        }
        _ => (None, schema),
    }
}

/// Render `[database].` as a prefix for a `sys.*` reference, or empty for the
/// connection's own database.
///
/// The name is bracket-quoted with embedded `]` doubled. Catalog names come
/// from `sys.databases`, but they reach here through the tree, so they are
/// quoted rather than trusted.
fn catalog_prefix(catalog: Option<&str>) -> String {
    match catalog {
        Some(db) => format!("{}.", bracket(db)),
        None => String::new(),
    }
}

#[async_trait]
impl DatabaseAdapter for MssqlAdapter {
    fn name(&self) -> &str {
        "SQL Server"
    }

    fn db_type(&self) -> DatabaseType {
        DatabaseType::SqlServer
    }

    fn current_database(&self) -> Option<String> {
        Some(self.pool.database.clone()).filter(|d| !d.is_empty())
    }

    async fn get_catalogs(&self) -> DbResult<Vec<Catalog>> {
        // state = 0 is ONLINE; HAS_DBACCESS drops the databases this login
        // cannot open, which would otherwise fail the moment they are expanded.
        let rows = self
            .fetch(
                "SELECT d.name FROM sys.databases d \
                 WHERE d.state = 0 AND HAS_DBACCESS(d.name) = 1 \
                 ORDER BY d.name",
                &[],
            )
            .await?;
        Ok(rows.iter().map(|r| Catalog { name: text(r, 0) }).collect())
    }

    async fn get_schemas(&self) -> DbResult<Vec<Schema>> {
        self.schemas_of(None).await
    }

    async fn get_schemas_in(&self, catalog: &str) -> DbResult<Vec<Schema>> {
        self.schemas_of(Some(catalog)).await
    }

    async fn get_tables(&self, schema: &str) -> DbResult<Vec<Table>> {
        let names = self
            .fetch_names(
                "SELECT t.name FROM {p}sys.tables t \
                 JOIN {p}sys.schemas s ON s.schema_id = t.schema_id \
                 WHERE s.name = @P1 AND t.is_ms_shipped = 0 \
                 ORDER BY t.name",
                schema,
            )
            .await?;
        Ok(names
            .into_iter()
            .map(|name| Table {
                name,
                schema: schema.to_string(),
                privilege: ObjectPrivilege::Full,
            })
            .collect())
    }

    async fn get_views(&self, schema: &str) -> DbResult<Vec<View>> {
        let names = self
            .fetch_names(
                "SELECT v.name FROM {p}sys.views v \
                 JOIN {p}sys.schemas s ON s.schema_id = v.schema_id \
                 WHERE s.name = @P1 AND v.is_ms_shipped = 0 \
                 ORDER BY v.name",
                schema,
            )
            .await?;
        Ok(names
            .into_iter()
            .map(|name| View {
                name,
                schema: schema.to_string(),
                valid: true,
                privilege: ObjectPrivilege::Full,
            })
            .collect())
    }

    async fn get_procedures(&self, schema: &str) -> DbResult<Vec<Procedure>> {
        let names = self
            .fetch_names(
                "SELECT p.name FROM {p}sys.procedures p \
                 JOIN {p}sys.schemas s ON s.schema_id = p.schema_id \
                 WHERE s.name = @P1 AND p.is_ms_shipped = 0 \
                 ORDER BY p.name",
                schema,
            )
            .await?;
        Ok(names
            .into_iter()
            .map(|name| Procedure {
                name,
                schema: schema.to_string(),
                valid: true,
                privilege: ObjectPrivilege::Full,
            })
            .collect())
    }

    async fn get_functions(&self, schema: &str) -> DbResult<Vec<Function>> {
        // FN = scalar, IF = inline table-valued, TF = multi-statement
        // table-valued, AF = CLR aggregate, FS/FT = CLR scalar/table.
        let names = self
            .fetch_names(
                "SELECT o.name FROM {p}sys.objects o \
                 JOIN {p}sys.schemas s ON s.schema_id = o.schema_id \
                 WHERE s.name = @P1 AND o.type IN ('FN','IF','TF','AF','FS','FT') \
                   AND o.is_ms_shipped = 0 \
                 ORDER BY o.name",
                schema,
            )
            .await?;
        Ok(names
            .into_iter()
            .map(|name| Function {
                name,
                schema: schema.to_string(),
                valid: true,
                privilege: ObjectPrivilege::Full,
            })
            .collect())
    }

    async fn get_columns(&self, schema: &str, table: &str) -> DbResult<Vec<Column>> {
        let rows = self.fetch_object(COLUMNS_SQL, schema, table).await?;
        Ok(rows
            .iter()
            .map(|r| Column {
                name: text(r, 0),
                data_type: format_type(
                    &text(r, 1),
                    r.get::<i16, _>(2).unwrap_or(0),
                    r.get::<u8, _>(3).unwrap_or(0),
                    r.get::<u8, _>(4).unwrap_or(0),
                ),
                nullable: r.get::<bool, _>(5).unwrap_or(true),
                is_primary_key: r.get::<i32, _>(6).unwrap_or(0) == 1,
            })
            .collect())
    }

    async fn get_indexes(&self, schema: &str) -> DbResult<Vec<Index>> {
        // Heaps have index_id 0 and no name; hypothetical indexes are stats.
        let names = self
            .fetch_names(
                "SELECT i.name FROM {p}sys.indexes i \
                 JOIN {p}sys.objects o ON o.object_id = i.object_id \
                 JOIN {p}sys.schemas s ON s.schema_id = o.schema_id \
                 WHERE s.name = @P1 AND i.name IS NOT NULL \
                   AND i.is_hypothetical = 0 AND o.is_ms_shipped = 0 \
                 ORDER BY i.name",
                schema,
            )
            .await?;
        Ok(names
            .into_iter()
            .map(|name| Index {
                name,
                schema: schema.to_string(),
            })
            .collect())
    }

    async fn get_triggers(&self, schema: &str) -> DbResult<Vec<Trigger>> {
        let names = self
            .fetch_names(
                "SELECT tr.name FROM {p}sys.triggers tr \
                 JOIN {p}sys.objects o ON o.object_id = tr.parent_id \
                 JOIN {p}sys.schemas s ON s.schema_id = o.schema_id \
                 WHERE s.name = @P1 AND tr.is_ms_shipped = 0 \
                 ORDER BY tr.name",
                schema,
            )
            .await?;
        Ok(names
            .into_iter()
            .map(|name| Trigger {
                name,
                schema: schema.to_string(),
            })
            .collect())
    }

    async fn get_sequences(&self, schema: &str) -> DbResult<Vec<Sequence>> {
        let names = self
            .fetch_names(
                "SELECT q.name FROM {p}sys.sequences q \
                 JOIN {p}sys.schemas s ON s.schema_id = q.schema_id \
                 WHERE s.name = @P1 ORDER BY q.name",
                schema,
            )
            .await?;
        Ok(names
            .into_iter()
            .map(|name| Sequence {
                name,
                schema: schema.to_string(),
            })
            .collect())
    }

    async fn get_types(&self, schema: &str) -> DbResult<Vec<DbType>> {
        let names = self
            .fetch_names(
                "SELECT t.name FROM {p}sys.types t \
                 JOIN {p}sys.schemas s ON s.schema_id = t.schema_id \
                 WHERE s.name = @P1 AND t.is_user_defined = 1 \
                 ORDER BY t.name",
                schema,
            )
            .await?;
        Ok(names
            .into_iter()
            .map(|name| DbType {
                name,
                schema: schema.to_string(),
            })
            .collect())
    }

    async fn get_foreign_keys(&self, schema: &str, table: &str) -> DbResult<Vec<ForeignKeyInfo>> {
        self.foreign_keys(schema, Some(table)).await
    }

    async fn get_schema_foreign_keys(&self, schema: &str) -> DbResult<Vec<ForeignKeyInfo>> {
        self.foreign_keys(schema, None).await
    }

    async fn get_source_code(&self, schema: &str, name: &str, _obj_type: &str) -> DbResult<String> {
        let rows = self
            .fetch_object(
                "SELECT m.definition FROM {p}sys.sql_modules m \
                 JOIN {p}sys.objects o ON o.object_id = m.object_id \
                 JOIN {p}sys.schemas s ON s.schema_id = o.schema_id \
                 WHERE s.name = @P1 AND o.name = @P2",
                schema,
                name,
            )
            .await?;
        // Encrypted modules (WITH ENCRYPTION) have a NULL definition.
        Ok(rows
            .first()
            .map(|r| create_or_alter(&text(r, 0)))
            .unwrap_or_default())
    }

    async fn get_table_ddl(&self, schema: &str, table: &str) -> DbResult<String> {
        let cols = self.get_columns(schema, table).await?;
        if cols.is_empty() {
            return Ok(format!("-- No columns found for {schema}.{table}"));
        }
        let (catalog, bare_schema) = split_qualified(schema);
        Ok(build_table_ddl(catalog, bare_schema, table, &cols))
    }

    async fn execute(&self, query: &str) -> DbResult<QueryResult> {
        let mut result = empty_result();
        exec::run(&self.pool, query, None, RowSink::Collect(&mut result)).await?;
        Ok(result)
    }

    async fn execute_streaming(
        &self,
        query: &str,
        tx: mpsc::Sender<DbResult<QueryBatch>>,
    ) -> DbResult<()> {
        exec::run(&self.pool, query, None, RowSink::Stream(&tx)).await
    }

    async fn execute_streaming_at(
        &self,
        query: &str,
        target: &QueryTarget,
        tx: mpsc::Sender<DbResult<QueryBatch>>,
    ) -> DbResult<()> {
        let pool = self.pool_of(target.database.as_deref()).await?;
        exec::run(&pool, query, target.schema.as_deref(), RowSink::Stream(&tx)).await
    }

    async fn execute_for_schema(&self, query: &str, schema: &str) -> DbResult<QueryResult> {
        let pool = self.pool_for(schema).await?;
        let mut result = empty_result();
        exec::run(&pool, query, None, RowSink::Collect(&mut result)).await?;
        Ok(result)
    }

    async fn execute_streaming_for_schema(
        &self,
        query: &str,
        schema: &str,
        tx: mpsc::Sender<DbResult<QueryBatch>>,
    ) -> DbResult<()> {
        let pool = self.pool_for(schema).await?;
        exec::run(&pool, query, None, RowSink::Stream(&tx)).await
    }
}

/// Render a SQL Server type with its length/precision, the way SSMS shows it.
///
/// `max_length` is in bytes, so the Unicode types report double their character
/// length, and -1 means the `(max)` variant.
fn format_type(name: &str, max_length: i16, precision: u8, scale: u8) -> String {
    match name {
        "decimal" | "numeric" => format!("{name}({precision},{scale})"),
        "datetime2" | "datetimeoffset" | "time" => format!("{name}({scale})"),
        "varchar" | "char" | "varbinary" | "binary" => {
            if max_length == -1 {
                format!("{name}(max)")
            } else {
                format!("{name}({max_length})")
            }
        }
        "nvarchar" | "nchar" => {
            if max_length == -1 {
                format!("{name}(max)")
            } else {
                format!("{name}({})", max_length / 2)
            }
        }
        _ => name.to_string(),
    }
}

const COLUMNS_SQL: &str = "SELECT c.name, ty.name AS type_name, c.max_length, \
            c.precision, c.scale, c.is_nullable, \
            CASE WHEN pk.column_id IS NOT NULL THEN 1 ELSE 0 END AS is_pk \
     FROM {p}sys.columns c \
     JOIN {p}sys.objects o ON o.object_id = c.object_id \
     JOIN {p}sys.schemas s ON s.schema_id = o.schema_id \
     JOIN {p}sys.types ty ON ty.user_type_id = c.user_type_id \
     OUTER APPLY ( \
         SELECT ic.column_id FROM {p}sys.index_columns ic \
         JOIN {p}sys.indexes i ON i.object_id = ic.object_id AND i.index_id = ic.index_id \
         WHERE i.is_primary_key = 1 \
           AND ic.object_id = c.object_id AND ic.column_id = c.column_id \
     ) pk \
     WHERE s.name = @P1 AND o.name = @P2 \
     ORDER BY c.column_id";

/// Foreign keys of one table (`@P2`), or of every table in the schema when
/// `@P2` is NULL.
const FOREIGN_KEYS_SQL: &str = "SELECT fk.name, pt.name, pc.name, rs.name, rt.name, rc.name \
     FROM {p}sys.foreign_keys fk \
     JOIN {p}sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id \
     JOIN {p}sys.tables pt ON pt.object_id = fk.parent_object_id \
     JOIN {p}sys.schemas ps ON ps.schema_id = pt.schema_id \
     JOIN {p}sys.columns pc ON pc.object_id = fkc.parent_object_id \
                        AND pc.column_id = fkc.parent_column_id \
     JOIN {p}sys.tables rt ON rt.object_id = fk.referenced_object_id \
     JOIN {p}sys.schemas rs ON rs.schema_id = rt.schema_id \
     JOIN {p}sys.columns rc ON rc.object_id = fkc.referenced_object_id \
                        AND rc.column_id = fkc.referenced_column_id \
     WHERE ps.name = @P1 AND (@P2 IS NULL OR pt.name = @P2) \
     ORDER BY pt.name, fk.name, fkc.constraint_column_id";

#[cfg(test)]
mod tests {
    use super::{catalog_prefix, format_type, split_qualified};

    #[test]
    fn qualified_schema_splits_on_the_database() {
        assert_eq!(split_qualified("BANCO.dbo"), (Some("BANCO"), "dbo"));
    }

    #[test]
    fn database_names_may_contain_dots() {
        assert_eq!(
            split_qualified("Company.Sales.dbo"),
            (Some("Company.Sales"), "dbo")
        );
        assert_eq!(catalog_prefix(Some("Company.Sales")), "[Company.Sales].");
    }

    #[test]
    fn bare_schema_targets_the_connections_own_database() {
        assert_eq!(split_qualified("dbo"), (None, "dbo"));
    }

    #[test]
    fn malformed_qualifications_fall_back_to_bare() {
        assert_eq!(split_qualified(".dbo"), (None, ".dbo"));
        assert_eq!(split_qualified("BANCO."), (None, "BANCO."));
    }

    #[test]
    fn prefix_is_bracket_quoted() {
        assert_eq!(catalog_prefix(Some("BANCO")), "[BANCO].");
        assert_eq!(catalog_prefix(None), "");
    }

    #[test]
    fn prefix_doubles_closing_brackets() {
        // Without doubling, a `]` in the name would end the quoted identifier
        // early and the rest would be parsed as SQL.
        assert_eq!(catalog_prefix(Some("we]rd")), "[we]]rd].");
    }

    #[test]
    fn template_expands_for_both_shapes() {
        let template = "SELECT s.name FROM {p}sys.schemas s";
        assert_eq!(
            template.replace("{p}", &catalog_prefix(Some("BANCO"))),
            "SELECT s.name FROM [BANCO].sys.schemas s"
        );
        assert_eq!(
            template.replace("{p}", &catalog_prefix(None)),
            "SELECT s.name FROM sys.schemas s"
        );
    }

    #[test]
    fn unicode_length_is_halved() {
        assert_eq!(format_type("nvarchar", 100, 0, 0), "nvarchar(50)");
    }

    #[test]
    fn byte_length_is_verbatim() {
        assert_eq!(format_type("varchar", 50, 0, 0), "varchar(50)");
    }

    #[test]
    fn max_variants() {
        assert_eq!(format_type("nvarchar", -1, 0, 0), "nvarchar(max)");
        assert_eq!(format_type("varbinary", -1, 0, 0), "varbinary(max)");
    }

    #[test]
    fn decimal_uses_precision_and_scale() {
        assert_eq!(format_type("decimal", 9, 18, 2), "decimal(18,2)");
    }

    #[test]
    fn plain_types_have_no_suffix() {
        assert_eq!(format_type("int", 4, 10, 0), "int");
        assert_eq!(
            format_type("uniqueidentifier", 16, 0, 0),
            "uniqueidentifier"
        );
    }
}
