//! MetadataIndex — central indexed store for database metadata.
//!
//! Replaces scattered tree walking in completion.rs and diagnostics.rs.
//! All methods are synchronous — the engine never does I/O.
//! Populated from AppState's sidebar tree and column_cache via the UI layer.

use std::collections::HashMap;

use crate::core::models::DatabaseType;
use crate::sql_engine::models::{ForeignKey, ResolvedColumn};

/// The kind of a database object in the metadata index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum ObjectKind {
    Table,
    View,
    MaterializedView,
    Procedure,
    Function,
    Package,
    Sequence,
    Index,
    Type,
    Trigger,
    Event,
}

/// Where the edited script is aimed, which decides how much of a name it has
/// to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamingLevel {
    /// The connection: names are written in full.
    Connection,
    /// One of its databases: `schema.table`.
    Database,
    /// A schema: just the table.
    Schema,
}

/// Entry for a single database object in the index.
#[derive(Debug, Clone)]
pub struct ObjectEntry {
    /// Original-case name for display in completion popup.
    pub display_name: String,
    /// Original-case schema name for display.
    pub schema_display: String,
    /// What kind of object this is.
    pub kind: ObjectKind,
}

/// A callable member of a PL/SQL package (function or procedure). Cached so
/// completion can suggest `pkg.foo()` from anywhere in the editor.
#[derive(Debug, Clone)]
pub struct PackageMember {
    pub name: String,
    pub kind: PackageMemberKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageMemberKind {
    Function,
    Procedure,
}

/// Qualified key for object lookup. Both fields stored UPPERCASE for
/// case-insensitive matching.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ObjectKey {
    schema: String,
    name: String,
}

/// Central metadata index. Populated incrementally as the sidebar tree loads.
///
/// All query methods are O(n) scans or HashMap lookups — fast enough for
/// interactive completion (typically <1000 objects per schema).
#[derive(Debug, Clone, Default)]
pub struct MetadataIndex {
    /// Known schemas: UPPERCASE key → display name.
    schemas: HashMap<String, String>,

    /// All known objects: (SCHEMA, NAME) → entry.
    objects: HashMap<ObjectKey, ObjectEntry>,

    /// Column cache: "SCHEMA.TABLE" (uppercase) → columns.
    columns: HashMap<String, Vec<ResolvedColumn>>,

    /// Package members: (SCHEMA, PACKAGE) uppercase → list of callable members.
    /// Populated on demand when the user opens a package — kept here so the
    /// completion engine can suggest `pkg.foo()` even from another tab.
    package_members: HashMap<(String, String), Vec<PackageMember>>,

    /// Pseudo-columns returned by a PL/SQL function used inside `TABLE(...)`.
    /// Key: (SCHEMA, PACKAGE, FUNCTION) uppercase — each component is empty
    /// string if the caller did not qualify it (e.g. top-level function uses
    /// ("", "", "FN")). Populated on demand from the Oracle adapter.
    function_return_columns: HashMap<(String, String, String), Vec<ResolvedColumn>>,

    /// Foreign key relationships (populated on demand).
    foreign_keys: Vec<ForeignKey>,

    /// Active database type.
    db_type: Option<DatabaseType>,

    /// The connection's own schema for unqualified references.
    default_schema: Option<String>,

    /// The schema of the script being edited, while it overrides the
    /// connection's.
    script_schema: Option<String>,

    /// Where the script being edited is aimed. `None` outside scripts.
    naming_level: Option<NamingLevel>,

    /// Databases a statement can name from any other (SQL Server):
    /// UPPERCASE key → display name. Empty for engines that cannot.
    catalogs: HashMap<String, String>,
}

impl MetadataIndex {
    pub fn new() -> Self {
        Self::default()
    }

    // -----------------------------------------------------------------------
    // Mutation methods — called by the UI layer to populate the index
    // -----------------------------------------------------------------------

    pub fn set_db_type(&mut self, db_type: DatabaseType) {
        self.db_type = Some(db_type);
    }

    #[allow(dead_code)]
    pub fn db_type(&self) -> Option<DatabaseType> {
        self.db_type
    }

    pub fn set_current_schema(&mut self, schema: &str) {
        self.default_schema = Some(schema.to_string());
    }

    /// The schema unqualified names resolve to: the edited script's own, or
    /// the connection's.
    pub fn current_schema(&self) -> Option<&str> {
        self.script_schema
            .as_deref()
            .or(self.default_schema.as_deref())
    }

    /// The connection's schema, whatever the edited script overrides it with.
    pub fn default_schema(&self) -> Option<&str> {
        self.default_schema.as_deref()
    }

    /// Follow the script being edited: where it is aimed, and the schema its
    /// unqualified names resolve to when that is not the connection's.
    /// Returns whether anything changed.
    pub fn set_script_context(&mut self, level: Option<NamingLevel>, schema: Option<&str>) -> bool {
        if self.naming_level == level && self.script_schema.as_deref() == schema {
            return false;
        }
        self.naming_level = level;
        self.script_schema = schema.map(str::to_string);
        true
    }

    pub fn naming_level(&self) -> Option<NamingLevel> {
        self.naming_level
    }

    /// Database part of the current schema, for connections whose schemas are
    /// named `database.schema`.
    pub fn current_catalog(&self) -> Option<&str> {
        self.current_schema()
            .and_then(|s| s.rsplit_once('.'))
            .map(|(db, _)| db)
            .filter(|db| !db.is_empty())
    }

    /// Replace the databases statements can name from any other.
    pub fn set_catalogs<'a>(&mut self, names: impl IntoIterator<Item = &'a str>) {
        self.catalogs = names
            .into_iter()
            .map(|n| (n.to_uppercase(), n.to_string()))
            .collect();
    }

    /// True when statements can name other databases (SQL Server).
    pub fn has_catalogs(&self) -> bool {
        !self.catalogs.is_empty()
    }

    /// Display name of a known database.
    pub fn catalog(&self, name: &str) -> Option<&str> {
        self.catalogs.get(&name.to_uppercase()).map(String::as_str)
    }

    /// Display names of the known databases.
    pub fn all_catalogs(&self) -> impl Iterator<Item = &str> {
        self.catalogs.values().map(String::as_str)
    }

    /// Bare names of the loaded schemas of one database.
    pub fn schemas_in_catalog(&self, catalog: &str) -> Vec<&str> {
        self.schemas
            .values()
            .filter_map(|s| s.rsplit_once('.'))
            .filter(|(db, _)| db.eq_ignore_ascii_case(catalog))
            .map(|(_, schema)| schema)
            .collect()
    }

    /// Whether the schemas of a database have been loaded.
    pub fn is_catalog_loaded(&self, catalog: &str) -> bool {
        !self.schemas_in_catalog(catalog).is_empty()
    }

    pub fn add_schema(&mut self, name: &str) {
        self.schemas.insert(name.to_uppercase(), name.to_string());
    }

    /// The index key of `name`: its own uppercase form when that schema is
    /// known, otherwise the `DATABASE.NAME` entry it stands for.
    ///
    /// With a catalog level (PostgreSQL, SQL Server) the explorer registers
    /// schemas as `database.schema`, while a script says `public.users`.
    /// The bare name resolves to the current database's schema first, and
    /// to the only database that has it otherwise.
    fn schema_key(&self, name: &str) -> String {
        let upper = name.to_uppercase();
        if upper.contains('.') || self.schemas.contains_key(&upper) {
            return upper;
        }
        let suffix = format!(".{upper}");
        if let Some(db) = self.current_catalog().map(str::to_uppercase) {
            let in_own = format!("{db}{suffix}");
            if self.schemas.contains_key(&in_own) {
                return in_own;
            }
        }
        // Where a statement can name any database, a bare schema is always the
        // current database's.
        if self.has_catalogs() {
            return upper;
        }
        let mut candidates = self.schemas.keys().filter(|k| k.ends_with(&suffix));
        match (candidates.next(), candidates.next()) {
            (Some(only), None) => only.clone(),
            _ => upper,
        }
    }

    /// Display name of the schema `name` stands for, when known.
    pub fn canonical_schema(&self, name: &str) -> Option<&str> {
        self.schemas.get(&self.schema_key(name)).map(String::as_str)
    }

    pub fn add_object(&mut self, schema: &str, name: &str, kind: ObjectKind) {
        let key = ObjectKey {
            schema: self.schema_key(schema),
            name: name.to_uppercase(),
        };
        self.objects.insert(
            key,
            ObjectEntry {
                display_name: name.to_string(),
                schema_display: schema.to_string(),
                kind,
            },
        );
    }

    pub fn cache_columns(&mut self, schema: &str, table: &str, columns: Vec<ResolvedColumn>) {
        let key = format!("{}.{}", self.schema_key(schema), table.to_uppercase());
        self.columns.insert(key, columns);
    }

    #[allow(dead_code)]
    pub fn add_foreign_key(&mut self, fk: ForeignKey) {
        self.foreign_keys.push(fk);
    }

    /// Clear all data (e.g., on connection change).
    pub fn clear(&mut self) {
        self.schemas.clear();
        self.objects.clear();
        self.columns.clear();
        self.package_members.clear();
        self.function_return_columns.clear();
        self.foreign_keys.clear();
        self.db_type = None;
        self.default_schema = None;
        self.script_schema = None;
        self.naming_level = None;
        self.catalogs.clear();
    }

    // -----------------------------------------------------------------------
    // Function return-type cache (for `TABLE(pkg.fn()) tb` completion)
    // -----------------------------------------------------------------------

    fn function_key(
        schema: Option<&str>,
        package: Option<&str>,
        function: &str,
    ) -> (String, String, String) {
        (
            schema.map(|s| s.to_uppercase()).unwrap_or_default(),
            package.map(|s| s.to_uppercase()).unwrap_or_default(),
            function.to_uppercase(),
        )
    }

    /// Cache the pseudo-columns of the type returned by a PL/SQL function.
    pub fn cache_function_return_columns(
        &mut self,
        schema: Option<&str>,
        package: Option<&str>,
        function: &str,
        columns: Vec<ResolvedColumn>,
    ) {
        self.function_return_columns
            .insert(Self::function_key(schema, package, function), columns);
    }

    /// Look up the cached return-type columns of a function.
    pub fn get_function_return_columns(
        &self,
        schema: Option<&str>,
        package: Option<&str>,
        function: &str,
    ) -> Option<&[ResolvedColumn]> {
        self.function_return_columns
            .get(&Self::function_key(schema, package, function))
            .map(|v| v.as_slice())
    }

    /// Whether the return columns for the given function have been loaded.
    pub fn has_function_return_columns_cached(
        &self,
        schema: Option<&str>,
        package: Option<&str>,
        function: &str,
    ) -> bool {
        self.function_return_columns
            .contains_key(&Self::function_key(schema, package, function))
    }

    // -----------------------------------------------------------------------
    // Query methods — called by the engine (analyzer, completion, diagnostics)
    // -----------------------------------------------------------------------

    /// Check if a name matches a known schema (case-insensitive).
    pub fn is_known_schema(&self, name: &str) -> bool {
        self.schemas.contains_key(&self.schema_key(name))
    }

    /// Check if any objects have been loaded for a schema.
    pub fn has_objects_loaded(&self, schema: &str) -> bool {
        let key = self.schema_key(schema);
        self.objects.keys().any(|k| k.schema == key)
    }

    /// Check if an object exists, optionally within a specific schema.
    #[allow(dead_code)]
    pub fn is_known_object(&self, schema: Option<&str>, name: &str) -> bool {
        let upper_name = name.to_uppercase();
        if let Some(s) = schema {
            self.objects.contains_key(&ObjectKey {
                schema: self.schema_key(s),
                name: upper_name,
            })
        } else {
            self.objects.keys().any(|k| k.name == upper_name)
        }
    }

    /// Check if a package with the given name exists in any (or a specific)
    /// schema. Used by the analyzer to detect `pkg.<cursor>` and
    /// `schema.pkg.<cursor>` completion contexts.
    pub fn has_package(&self, schema: Option<&str>, package_name: &str) -> bool {
        let upper = package_name.to_uppercase();
        match schema {
            Some(s) => {
                let s_upper = self.schema_key(s);
                self.objects.iter().any(|(k, entry)| {
                    k.schema == s_upper && k.name == upper && entry.kind == ObjectKind::Package
                })
            }
            None => self
                .objects
                .iter()
                .any(|(k, entry)| k.name == upper && entry.kind == ObjectKind::Package),
        }
    }

    /// Replace the cached members of a package. Called when the user opens
    /// a package — extract_names() in app/messages.rs gives us the lists.
    pub fn set_package_members(
        &mut self,
        schema: &str,
        package: &str,
        members: Vec<PackageMember>,
    ) {
        let key = (schema.to_uppercase(), package.to_uppercase());
        self.package_members.insert(key, members);
    }

    /// Get the cached callable members of a package. Returns an empty slice
    /// if the package hasn't been loaded yet.
    pub fn package_members(&self, schema: &str, package: &str) -> &[PackageMember] {
        let key = (schema.to_uppercase(), package.to_uppercase());
        self.package_members
            .get(&key)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Resolve the schema that owns a package by name (any schema). Returns
    /// the first match.
    pub fn schema_for_package(&self, package_name: &str) -> Option<&str> {
        let upper = package_name.to_uppercase();
        self.objects
            .iter()
            .find(|(k, entry)| k.name == upper && entry.kind == ObjectKind::Package)
            .map(|(k, _)| k.schema.as_str())
    }

    /// Get cached columns for a table. Returns None if not yet loaded.
    pub fn get_columns(&self, schema: &str, table: &str) -> Option<&[ResolvedColumn]> {
        let key = format!("{}.{}", self.schema_key(schema), table.to_uppercase());
        self.columns.get(&key).map(|v| v.as_slice())
    }

    /// Check if columns are already cached for a table.
    pub fn has_columns_cached(&self, schema: &str, table: &str) -> bool {
        let key = format!("{}.{}", self.schema_key(schema), table.to_uppercase());
        self.columns.contains_key(&key)
    }

    /// All schemas whose names start with `prefix` (case-insensitive).
    #[allow(dead_code)]
    pub fn schemas_matching(&self, prefix: &str) -> Vec<&str> {
        let upper = prefix.to_uppercase();
        self.schemas
            .iter()
            .filter(|(key, _)| key.starts_with(&upper))
            .map(|(_, display)| display.as_str())
            .collect()
    }

    /// All schema display names.
    pub fn all_schemas(&self) -> Vec<&str> {
        self.schemas.values().map(|s| s.as_str()).collect()
    }

    /// All objects of given kinds, optionally filtered by schema.
    pub fn objects_by_kind(&self, schema: Option<&str>, kinds: &[ObjectKind]) -> Vec<&ObjectEntry> {
        let schema_upper = schema.map(|s| self.schema_key(s));
        self.objects
            .iter()
            .filter(|(key, entry)| {
                kinds.contains(&entry.kind)
                    && schema_upper.as_ref().is_none_or(|s| key.schema == *s)
            })
            .map(|(_, entry)| entry)
            .collect()
    }

    /// Find tables with FK relationships to a given table (for JOIN suggestions).
    pub fn fk_related_tables(&self, schema: &str, table: &str) -> Vec<&ForeignKey> {
        let s = schema.to_uppercase();
        let t = table.to_uppercase();
        self.foreign_keys
            .iter()
            .filter(|fk| {
                (fk.from_schema.to_uppercase() == s && fk.from_table.to_uppercase() == t)
                    || (fk.to_schema.to_uppercase() == s && fk.to_table.to_uppercase() == t)
            })
            .collect()
    }

    /// Find the schema for an unqualified object name: the current schema,
    /// then the current database, then — where an unqualified name cannot
    /// mean another database's object — nothing else; otherwise any schema.
    pub fn resolve_schema_for(&self, object_name: &str) -> Option<&str> {
        let name = object_name.to_uppercase();
        if let Some(current) = self.current_schema() {
            let key = ObjectKey {
                schema: self.schema_key(current),
                name: name.clone(),
            };
            if let Some(entry) = self.objects.get(&key) {
                return Some(entry.schema_display.as_str());
            }
        }
        let mut matches = self
            .objects
            .iter()
            .filter(|(key, _)| key.name == name)
            .map(|(_, entry)| entry.schema_display.as_str());
        match self.current_catalog() {
            Some(_) => matches.find(|schema| self.in_current_catalog(schema)),
            None => matches.next(),
        }
    }

    /// Whether a schema registered by the explorer belongs to the current
    /// database. Always true for connections without a catalog level.
    pub fn in_current_catalog(&self, schema: &str) -> bool {
        match (self.current_catalog(), schema.rsplit_once('.')) {
            (Some(current), Some((db, _))) => db.eq_ignore_ascii_case(current),
            _ => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_index() -> MetadataIndex {
        let mut idx = MetadataIndex::new();
        idx.set_db_type(DatabaseType::Oracle);
        idx.set_current_schema("HR");
        idx.add_schema("HR");
        idx.add_schema("FINANCE");
        idx.add_object("HR", "EMPLOYEES", ObjectKind::Table);
        idx.add_object("HR", "DEPARTMENTS", ObjectKind::Table);
        idx.add_object("HR", "EMPLOYEE_SUMMARY", ObjectKind::View);
        idx.add_object("FINANCE", "INVOICES", ObjectKind::Table);
        idx
    }

    #[test]
    fn a_script_database_decides_what_bare_names_mean() {
        let mut idx = MetadataIndex::new();
        idx.set_catalogs(["Sales", "Audit"]);
        for schema in ["Sales.dbo", "Audit.dbo", "Audit.log"] {
            idx.add_schema(schema);
        }
        idx.add_object("Sales.dbo", "Orders", ObjectKind::Table);
        idx.add_object("Audit.dbo", "Orders", ObjectKind::Table);
        idx.add_object("Audit.log", "Events", ObjectKind::Table);
        idx.set_current_schema("Sales.dbo");
        assert_eq!(idx.resolve_schema_for("orders"), Some("Sales.dbo"));
        assert_eq!(idx.resolve_schema_for("events"), None, "another database's");
        assert!(!idx.is_known_schema("log"));

        let level = Some(NamingLevel::Schema);
        assert!(idx.set_script_context(level, Some("Audit.dbo")));
        assert!(!idx.set_script_context(level, Some("Audit.dbo")));
        assert_eq!(idx.resolve_schema_for("orders"), Some("Audit.dbo"));
        assert_eq!(idx.resolve_schema_for("events"), Some("Audit.log"));
        assert_eq!(idx.canonical_schema("log"), Some("Audit.log"));
        assert_eq!(idx.default_schema(), Some("Sales.dbo"));

        idx.set_script_context(None, None);
        assert_eq!(idx.current_schema(), Some("Sales.dbo"));
        let mut schemas = idx.schemas_in_catalog("audit");
        schemas.sort();
        assert_eq!(schemas, ["dbo", "log"]);
        assert_eq!(idx.catalog("sales"), Some("Sales"));
    }

    #[test]
    fn bare_schema_names_resolve_to_the_current_database() {
        let mut idx = MetadataIndex::new();
        idx.set_db_type(DatabaseType::PostgreSQL);
        idx.add_schema("identity.public");
        idx.add_schema("tenants.public");
        idx.add_schema("tenants.audit");
        idx.set_current_schema("identity.public");
        idx.add_object("identity.public", "users", ObjectKind::Table);
        idx.add_object("tenants.audit", "events", ObjectKind::Table);

        assert!(
            idx.is_known_schema("public"),
            "public is the current database's"
        );
        assert_eq!(idx.canonical_schema("public"), Some("identity.public"));
        assert_eq!(
            idx.canonical_schema("audit"),
            Some("tenants.audit"),
            "only one database has it"
        );
        assert!(!idx.is_known_schema("nope"));
        assert!(idx.has_objects_loaded("public"));
        assert!(idx.is_known_object(Some("public"), "users"));
        assert_eq!(
            idx.objects_by_kind(Some("audit"), &[ObjectKind::Table])
                .len(),
            1
        );

        idx.cache_columns("public", "users", vec![]);
        assert!(
            idx.has_columns_cached("identity.public", "users"),
            "cached under the real key"
        );
        assert!(idx.get_columns("public", "users").is_some());
    }

    #[test]
    fn is_known_schema_case_insensitive() {
        let idx = sample_index();
        assert!(idx.is_known_schema("hr"));
        assert!(idx.is_known_schema("HR"));
        assert!(idx.is_known_schema("Hr"));
        assert!(!idx.is_known_schema("SALES"));
    }

    #[test]
    fn is_known_object_qualified() {
        let idx = sample_index();
        assert!(idx.is_known_object(Some("HR"), "employees"));
        assert!(idx.is_known_object(Some("hr"), "EMPLOYEES"));
        assert!(!idx.is_known_object(Some("HR"), "INVOICES"));
    }

    #[test]
    fn is_known_object_unqualified() {
        let idx = sample_index();
        assert!(idx.is_known_object(None, "employees"));
        assert!(idx.is_known_object(None, "INVOICES"));
        assert!(!idx.is_known_object(None, "NONEXISTENT"));
    }

    #[test]
    fn schemas_matching_prefix() {
        let idx = sample_index();
        let matches = idx.schemas_matching("F");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0], "FINANCE");

        let matches = idx.schemas_matching("");
        assert_eq!(matches.len(), 2);
    }

    #[test]
    fn objects_by_kind_filtered() {
        let idx = sample_index();
        let tables = idx.objects_by_kind(Some("HR"), &[ObjectKind::Table]);
        assert_eq!(tables.len(), 2);

        let views = idx.objects_by_kind(Some("HR"), &[ObjectKind::View]);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].display_name, "EMPLOYEE_SUMMARY");
    }

    #[test]
    fn column_cache() {
        let mut idx = sample_index();
        assert!(!idx.has_columns_cached("HR", "EMPLOYEES"));
        assert!(idx.get_columns("HR", "EMPLOYEES").is_none());

        idx.cache_columns(
            "HR",
            "EMPLOYEES",
            vec![ResolvedColumn {
                name: "EMPLOYEE_ID".to_string(),
                data_type: "NUMBER".to_string(),
                nullable: false,
                is_primary_key: true,
                table_schema: "HR".to_string(),
                table_name: "EMPLOYEES".to_string(),
            }],
        );

        assert!(idx.has_columns_cached("HR", "EMPLOYEES"));
        assert!(idx.has_columns_cached("hr", "employees")); // case-insensitive
        let cols = idx.get_columns("HR", "EMPLOYEES").unwrap();
        assert_eq!(cols.len(), 1);
        assert_eq!(cols[0].name, "EMPLOYEE_ID");
    }

    #[test]
    fn fk_related_tables() {
        let mut idx = sample_index();
        idx.add_foreign_key(ForeignKey {
            constraint_name: "FK_EMP_DEPT".to_string(),
            from_schema: "HR".to_string(),
            from_table: "EMPLOYEES".to_string(),
            from_columns: vec!["DEPARTMENT_ID".to_string()],
            to_schema: "HR".to_string(),
            to_table: "DEPARTMENTS".to_string(),
            to_columns: vec!["DEPARTMENT_ID".to_string()],
        });

        let related = idx.fk_related_tables("HR", "EMPLOYEES");
        assert_eq!(related.len(), 1);
        assert_eq!(related[0].to_table, "DEPARTMENTS");

        // Also found from the other side
        let related = idx.fk_related_tables("HR", "DEPARTMENTS");
        assert_eq!(related.len(), 1);
    }

    #[test]
    fn resolve_schema_for_object() {
        let idx = sample_index();
        assert_eq!(idx.resolve_schema_for("employees"), Some("HR"));
        assert_eq!(idx.resolve_schema_for("INVOICES"), Some("FINANCE"));
        assert_eq!(idx.resolve_schema_for("nonexistent"), None);
    }

    #[test]
    fn clear_resets_everything() {
        let mut idx = sample_index();
        idx.clear();
        assert!(!idx.is_known_schema("HR"));
        assert!(!idx.is_known_object(None, "EMPLOYEES"));
        assert!(idx.db_type().is_none());
        assert!(idx.current_schema().is_none());
    }
}
