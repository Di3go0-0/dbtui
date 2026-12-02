use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectPrivilege {
    Full,     // SELECT + DML, or EXECUTE
    ReadOnly, // SELECT only
    Execute,  // EXECUTE only (routines)
    Unknown,  // Not yet loaded / default
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DatabaseType {
    Oracle,
    PostgreSQL,
    MySQL,
    SqlServer,
}

impl std::fmt::Display for DatabaseType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DatabaseType::Oracle => write!(f, "Oracle"),
            DatabaseType::PostgreSQL => write!(f, "PostgreSQL"),
            DatabaseType::MySQL => write!(f, "MySQL"),
            DatabaseType::SqlServer => write!(f, "SQL Server"),
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnectionId(pub u64);

#[derive(Debug, Clone)]
pub struct Schema {
    pub name: String,
}

/// A database, for engines that place a catalog level above schemas.
///
/// Only SQL Server reports these: one server hosts many databases, each with
/// its own schemas. Postgres and Oracle fix the database at connection time,
/// and MySQL's database *is* its schema, so all three report none.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Catalog {
    pub name: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Table {
    pub name: String,
    pub schema: String,
    pub privilege: ObjectPrivilege,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct View {
    pub name: String,
    pub schema: String,
    pub valid: bool,
    pub privilege: ObjectPrivilege,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Package {
    pub name: String,
    pub schema: String,
    pub has_body: bool,
    pub valid: bool,
    pub privilege: ObjectPrivilege,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Procedure {
    pub name: String,
    pub schema: String,
    pub valid: bool,
    pub privilege: ObjectPrivilege,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Function {
    pub name: String,
    pub schema: String,
    pub valid: bool,
    pub privilege: ObjectPrivilege,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct MaterializedView {
    pub name: String,
    pub schema: String,
    pub valid: bool,
    pub privilege: ObjectPrivilege,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Index {
    pub name: String,
    pub schema: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Sequence {
    pub name: String,
    pub schema: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct DbType {
    pub name: String,
    pub schema: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct Trigger {
    pub name: String,
    pub schema: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct DbEvent {
    pub name: String,
    pub schema: String,
}

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub is_primary_key: bool,
}

#[derive(Debug, Clone)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub elapsed: Option<std::time::Duration>,
}

#[derive(Debug, Clone)]
pub struct PackageContent {
    pub declaration: String,
    pub body: Option<String>,
}

/// One column of a foreign key constraint, as the database reports it.
///
/// A constraint spanning several columns yields one value per column, all
/// sharing `constraint_name`, in key order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyInfo {
    pub constraint_name: String,
    /// Table the constraint is declared on.
    pub table_name: String,
    pub column_name: String,
    pub referenced_schema: String,
    pub referenced_table: String,
    pub referenced_column: String,
}

/// Server-side compilation diagnostic (from PREPARE, USER_ERRORS, etc.).
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct CompileDiagnostic {
    pub line: usize,
    pub col: usize,
    pub message: String,
    pub severity: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub name: String,
    pub db_type: DatabaseType,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub database: Option<String>,
    #[serde(default = "default_group")]
    pub group: String,
}

fn default_group() -> String {
    "Default".to_string()
}

/// Where a script runs: a connection, one of its databases, or a schema.
///
/// MySQL's databases are schemas here, as everywhere else; Oracle has no
/// databases to choose from.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryTarget {
    pub database: Option<String>,
    pub schema: Option<String>,
}

impl QueryTarget {
    pub fn database(name: impl Into<String>) -> Self {
        Self {
            database: Some(name.into()),
            schema: None,
        }
    }

    /// A schema as the explorer names it: `database.schema` when the
    /// connection has a catalog level (the database may contain dots), the
    /// bare name otherwise.
    pub fn from_schema(name: &str, has_catalogs: bool) -> Self {
        match name.rsplit_once('.') {
            Some((database, schema)) if has_catalogs => Self {
                database: Some(database.to_string()),
                schema: Some(schema.to_string()),
            },
            _ => Self {
                database: None,
                schema: Some(name.to_string()),
            },
        }
    }

    /// Neither a database nor a schema: the connection as it is.
    pub fn is_connection(&self) -> bool {
        self.database.is_none() && self.schema.is_none()
    }

    /// The schema in the explorer's form.
    pub fn qualified_schema(&self) -> Option<String> {
        match (&self.database, &self.schema) {
            (Some(database), Some(schema)) => Some(format!("{database}.{schema}")),
            (None, Some(schema)) => Some(schema.clone()),
            (_, None) => None,
        }
    }
}

/// `database.schema`, `database` or `schema`; empty for a connection.
impl std::fmt::Display for QueryTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.qualified_schema(), &self.database) {
            (Some(schema), _) => f.write_str(&schema),
            (None, Some(database)) => f.write_str(database),
            (None, None) => Ok(()),
        }
    }
}
