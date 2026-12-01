//! The schema (or database) a script tab runs against: picking it, remembering
//! it, and keeping completion and diagnostics on the same one.

use super::*;
use crate::ui::state::{SchemaPickerEntry, ScriptSchemaPicker};

impl App {
    pub(super) fn open_script_schema_picker(&mut self) {
        self.pending_schema_picker = None;
        let Some(tab) = self.state.active_tab() else {
            return;
        };
        if !matches!(tab.kind, TabKind::Script { .. }) {
            self.state.status_message = "Schema selection applies to script tabs".to_string();
            return;
        }
        let tab_id = tab.id;
        let current = tab.kind.schema_override().map(|s| s.to_string());
        let Some(conn_name) = tab.kind.conn_name().map(|c| c.to_string()) else {
            self.state.status_message = "Assign a connection to this script first".to_string();
            return;
        };

        let entries = self.schema_picker_entries(&conn_name);
        if entries.is_empty() {
            // Nothing is known about this connection yet: load it and open
            // the picker as soon as the list arrives.
            self.pending_schema_picker = Some(tab_id);
            self.spawn_load_schemas(&conn_name);
            self.state.status_message = format!("Loading schemas of {conn_name}...");
            return;
        }

        let picks_databases = self.state.db_type_of(&conn_name) == Some(DatabaseType::SqlServer);
        let mut picker = ScriptSchemaPicker::new(entries, picks_databases);
        if let Some(current) = current {
            picker.select(&current);
        }
        self.state.dialogs.script_schema_picker = Some(picker);
        self.state.overlay = Some(Overlay::ScriptSchema);
    }

    /// Open the picker that was waiting for `conn_name`'s metadata.
    pub(super) fn open_pending_schema_picker(&mut self, conn_name: &str) {
        let waiting = self.pending_schema_picker.is_some_and(|tab_id| {
            self.state
                .active_tab()
                .is_some_and(|t| t.id == tab_id && t.kind.conn_name() == Some(conn_name))
        });
        if !waiting {
            return;
        }
        self.pending_schema_picker = None;
        // Still nothing to offer: do not ask the server again and again.
        if self.state.overlay.is_none() && !self.schema_picker_entries(conn_name).is_empty() {
            self.open_script_schema_picker();
        }
    }

    /// What the picker offers for a connection.
    ///
    /// Without a catalog level: its schemas. PostgreSQL: every database, and
    /// under each the schemas loaded so far. SQL Server: the databases only —
    /// a session has no default schema to set there, so the schema is written
    /// in the statement (`sales.orders`).
    fn schema_picker_entries(&self, conn_name: &str) -> Vec<SchemaPickerEntry> {
        let index = self.state.engine.metadata_indexes.get(conn_name);
        let mut schemas: Vec<String> = index
            .map(|idx| idx.all_schemas().iter().map(|s| s.to_string()).collect())
            .unwrap_or_default();
        schemas.sort();
        let entry = |label: &str, schema: String, indented| SchemaPickerEntry {
            label: label.to_string(),
            schema,
            indented,
        };

        let catalogs = self.state.catalog_names_for_conn(conn_name);
        if catalogs.is_empty() {
            return schemas
                .into_iter()
                .map(|s| entry(&s.clone(), s, false))
                .collect();
        }
        let db_type = self.state.db_type_of(conn_name);
        let mut entries = Vec::new();
        for catalog in &catalogs {
            entries.push(entry(catalog, default_schema_of(db_type, catalog), false));
            if db_type == Some(DatabaseType::SqlServer) {
                continue;
            }
            for schema in &schemas {
                if let Some((db, bare)) = schema.rsplit_once('.')
                    && db == catalog
                {
                    entries.push(entry(bare, schema.clone(), true));
                }
            }
        }
        entries
    }

    pub(super) fn set_script_schema(&mut self, schema: Option<String>) {
        let Some(tab) = self.state.active_tab() else {
            return;
        };
        let tab_id = tab.id;
        let is_sql_server = tab
            .kind
            .conn_name()
            .and_then(|c| self.state.db_type_of(c))
            .is_some_and(|db| db == DatabaseType::SqlServer);
        self.assign_script_schema(tab_id, schema.clone());
        self.state.status_message = match schema {
            Some(s) if is_sql_server => {
                let database = s.rsplit_once('.').map_or(s.as_str(), |(db, _)| db);
                format!("Script database: {database}")
            }
            Some(s) => format!("Script schema: {s}"),
            None => "Script schema: follows connection".to_string(),
        };
    }

    /// Give a script tab its schema, remember it with the script, and load
    /// the metadata completion needs there.
    fn assign_script_schema(&mut self, tab_id: TabId, schema: Option<String>) {
        let Some(tab) = self.state.find_tab_mut(tab_id) else {
            return;
        };
        let TabKind::Script {
            schema: tab_schema,
            name,
            file_path,
            conn_name,
        } = &mut tab.kind
        else {
            return;
        };
        *tab_schema = schema.clone();
        persistence::save_script_schema(script_key(name, file_path.as_deref()), schema.as_deref());
        let conn_name = conn_name.clone();
        self.sync_script_schema();
        if let Some(conn_name) = conn_name
            && let Some((catalog, _)) = schema.as_deref().and_then(|s| s.rsplit_once('.'))
        {
            self.load_catalog_if_needed(&conn_name, catalog);
        }
        self.refresh_active_diagnostics();
    }

    /// Follow a script whose run ended in another database (`USE other`).
    pub(super) fn follow_used_database(&mut self, tab_id: TabId, database: &str) {
        let Some(conn_name) = self
            .state
            .find_tab(tab_id)
            .and_then(|t| t.kind.conn_name().map(str::to_string))
        else {
            return;
        };
        // Spelled the way the explorer lists it, whatever the script's case.
        let database = self
            .state
            .catalog_names_for_conn(&conn_name)
            .into_iter()
            .find(|c| c.eq_ignore_ascii_case(database))
            .unwrap_or_else(|| database.to_string());
        let schema = default_schema_of(self.state.db_type_of(&conn_name), &database);
        self.assign_script_schema(tab_id, Some(schema));
        self.state.status_message = format!("Script database: {database}");
    }

    /// Load the schemas of a database unless they are loaded or on their way.
    pub(super) fn load_catalog_if_needed(&mut self, conn_name: &str, catalog: &str) {
        let known = self
            .state
            .catalog_names_for_conn(conn_name)
            .iter()
            .any(|c| c == catalog);
        let loaded = self
            .state
            .engine
            .metadata_indexes
            .get(conn_name)
            .is_some_and(|idx| idx.is_catalog_loaded(catalog));
        if !known || loaded || !self.adapters.contains_key(conn_name) {
            return;
        }
        let key = (conn_name.to_string(), catalog.to_string());
        if self.catalogs_loading.insert(key) {
            self.spawn_load_catalog_schemas(conn_name, catalog);
        }
    }

    /// Load the databases that open scripts of a connection run against, so a
    /// script reopened with its database completes there right away.
    pub(super) fn load_script_catalogs(&mut self, conn_name: &str) {
        let wanted: Vec<String> = self
            .state
            .tabs
            .iter()
            .filter(|t| t.kind.conn_name() == Some(conn_name))
            .filter_map(|t| t.kind.schema_override()?.rsplit_once('.'))
            .map(|(catalog, _)| catalog.to_string())
            .collect();
        for catalog in wanted {
            self.load_catalog_if_needed(conn_name, &catalog);
        }
    }

    /// Point every connection's index at the schema the active tab runs in.
    /// The override belongs to that tab: another script on the same
    /// connection must not resolve its names there.
    pub(super) fn sync_script_schema(&mut self) {
        let active = self.state.active_tab().and_then(|tab| {
            let conn = tab.kind.conn_name()?;
            Some((conn.to_string(), tab.kind.context_schema()?.to_string()))
        });
        let mut changed = false;
        for (conn, index) in &mut self.state.engine.metadata_indexes {
            let schema = active
                .as_ref()
                .filter(|(name, _)| name == conn)
                .map(|(_, schema)| schema.as_str());
            changed |= index.set_script_schema(schema);
        }
        if changed {
            self.state.engine.analysis_cache = None;
        }
    }
}

/// `database.schema` for the schema a database is entered through.
pub(super) fn default_schema_of(db_type: Option<DatabaseType>, database: &str) -> String {
    match db_type {
        Some(DatabaseType::SqlServer) => format!("{database}.dbo"),
        _ => format!("{database}.public"),
    }
}

/// Key a script's settings are remembered under: its path, or its name while
/// it has not been saved.
pub(super) fn script_key<'a>(name: &'a str, file_path: Option<&'a str>) -> &'a str {
    file_path.map_or(name, |fp| fp.strip_suffix(".sql").unwrap_or(fp))
}
