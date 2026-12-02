//! Where a script runs — a connection, one of its databases, or a schema:
//! choosing it, remembering it, and keeping completion and diagnostics there.

use super::*;
use crate::core::models::QueryTarget;
use crate::sql_engine::metadata::NamingLevel;
use crate::ui::state::{ConnStatus, TargetPicker};

impl App {
    /// Open the picker on what the active script is aimed at.
    pub(super) fn open_target_picker(&mut self) {
        let Some(TabKind::Script {
            conn_name, target, ..
        }) = self.state.active_tab().map(|t| t.kind.clone())
        else {
            self.state.status_message =
                "Connection, database and schema are chosen in a script tab".to_string();
            return;
        };
        let connections = self.pickable_connections();
        if connections.is_empty() {
            self.state.status_message = "No connections available".to_string();
            return;
        }
        self.state.dialogs.target_picker = Some(TargetPicker::new(connections));
        self.state.overlay = Some(Overlay::ScriptTarget);
        let conn = conn_name.or_else(|| self.state.conn.name.clone());
        if let Some(conn) = conn {
            self.state.select_target(&conn, &target);
        }
    }

    /// Connected ones first, then the rest, each by name.
    fn pickable_connections(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .state
            .dialogs
            .saved_connections
            .iter()
            .map(|c| c.name.clone())
            .collect();
        names.extend(self.adapters.keys().cloned());
        names.sort_by_key(|n| (!self.adapters.contains_key(n), n.to_lowercase()));
        names.dedup();
        names
    }

    /// Fetch what the picker's focused column needs: the connection, or the
    /// schemas of the highlighted database.
    pub(super) fn load_target_column(&mut self) {
        let Some(column) = self.state.dialogs.target_picker.as_ref().map(|p| p.column) else {
            return;
        };
        let columns = self.state.target_columns();
        let highlighted = |at: usize| -> Option<String> {
            let picker = self.state.dialogs.target_picker.as_ref()?;
            columns.get(at)?.items.get(picker.cursor(at)).cloned()
        };
        let Some(conn) = highlighted(0) else { return };
        let database = highlighted(1);
        if column >= 1 {
            self.ensure_connection(&conn);
        }
        if column == 2
            && let Some(database) = database
        {
            self.load_catalog_if_needed(&conn, &database);
        }
    }

    /// Connect, or load the metadata of a connection that has none yet.
    fn ensure_connection(&mut self, conn_name: &str) {
        if !self.adapters.contains_key(conn_name) {
            if self.state.conn_status(conn_name) != Some(&ConnStatus::Connecting) {
                self.connect_by_name(conn_name);
            }
            return;
        }
        let has_metadata = self
            .state
            .engine
            .metadata_indexes
            .get(conn_name)
            .is_some_and(|idx| !idx.all_schemas().is_empty())
            || !self.state.catalog_names_for_conn(conn_name).is_empty();
        if !has_metadata {
            self.spawn_load_schemas(conn_name);
        }
    }

    /// Assign a connection to the active script, keeping where in it the
    /// script runs when it already was that one.
    pub(super) fn set_script_connection(&mut self, conn_name: &str) {
        let target = self
            .state
            .active_tab()
            .filter(|t| t.kind.conn_name() == Some(conn_name))
            .and_then(|t| t.kind.target().cloned())
            .unwrap_or_default();
        self.set_script_target(conn_name, target);
    }

    /// Aim the active script.
    pub(super) fn set_script_target(&mut self, conn_name: &str, target: QueryTarget) {
        let Some(tab_id) = self.state.active_tab().map(|t| t.id) else {
            return;
        };
        self.ensure_connection(conn_name);
        self.assign_script_target(tab_id, conn_name, target.clone());
        let (level, name) = self.state.describe_target(conn_name, &target);
        self.state.status_message = if target.is_connection() {
            format!("Script \u{2192} {conn_name}")
        } else {
            format!("Script \u{2192} {level} {name} of {conn_name}")
        };
    }

    /// Give a script its connection and target, remember them with it, and
    /// load the metadata completion needs there.
    fn assign_script_target(&mut self, tab_id: TabId, conn_name: &str, target: QueryTarget) {
        let Some(tab) = self.state.find_tab_mut(tab_id) else {
            return;
        };
        let TabKind::Script {
            target: tab_target,
            name,
            file_path,
            conn_name: tab_conn,
        } = &mut tab.kind
        else {
            return;
        };
        *tab_target = target.clone();
        *tab_conn = Some(conn_name.to_string());
        let key = script_key(name, file_path.as_deref());
        save_script_connection(key, conn_name);
        persistence::save_script_target(key, &target);
        self.sync_script_context();
        self.load_target(conn_name, &target);
        self.refresh_active_diagnostics();
    }

    /// Load the database, and the tables of the schema, a script is aimed at.
    fn load_target(&mut self, conn_name: &str, target: &QueryTarget) {
        if let Some(database) = &target.database {
            self.load_catalog_if_needed(conn_name, database);
        }
        // Without databases the schemas are listed at once, but their tables
        // arrive one schema after the other: this one is wanted now.
        if target.database.is_none()
            && let Some(schema) = &target.schema
            && let Some(adapter) = self.adapter_for(conn_name)
            && self
                .state
                .engine
                .metadata_indexes
                .get(conn_name)
                .is_some_and(|idx| !idx.has_objects_loaded(schema))
        {
            for category in ["Tables", "Views"] {
                self.spawn_load_children_for(conn_name, schema, category, &adapter);
            }
        }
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
        let target = if self.state.target_db_type(&conn_name) == Some(DatabaseType::MySQL) {
            QueryTarget::from_schema(database, false)
        } else {
            // Spelled the way the explorer lists it, whatever the script's case.
            let database = self
                .state
                .catalog_names_for_conn(&conn_name)
                .into_iter()
                .find(|c| c.eq_ignore_ascii_case(database))
                .unwrap_or_else(|| database.to_string());
            QueryTarget::database(database)
        };
        self.assign_script_target(tab_id, &conn_name, target.clone());
        self.state.status_message = format!("Script \u{2192} database {target} of {conn_name}");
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

    /// Load where the open scripts of a connection are aimed, so a script
    /// reopened with its database completes there right away.
    pub(super) fn load_script_targets(&mut self, conn_name: &str) {
        let targets: Vec<QueryTarget> = self
            .state
            .tabs
            .iter()
            .filter(|t| t.kind.conn_name() == Some(conn_name))
            .filter_map(|t| t.kind.target().cloned())
            .collect();
        for target in targets {
            self.load_target(conn_name, &target);
        }
    }

    /// Point every connection's index at where the active tab is aimed. That
    /// belongs to the tab: another script on the same connection must not
    /// resolve its names there.
    pub(super) fn sync_script_context(&mut self) {
        let active = self.state.active_tab().and_then(|tab| {
            let conn = tab.kind.conn_name().or(self.state.conn.name.as_deref())?;
            let context = match tab.kind.target() {
                Some(target) => {
                    let level = match (&target.database, &target.schema) {
                        (_, Some(_)) => NamingLevel::Schema,
                        (Some(_), None) => NamingLevel::Database,
                        (None, None) => NamingLevel::Connection,
                    };
                    let schema = effective_schema(self.state.target_db_type(conn), target);
                    (Some(level), schema)
                }
                None => (None, Some(tab.kind.source_schema()?.to_string())),
            };
            Some((conn.to_string(), context))
        });
        let mut changed = false;
        for (conn, index) in &mut self.state.engine.metadata_indexes {
            let (level, schema) = match &active {
                Some((name, (level, schema))) if name == conn => (*level, schema.as_deref()),
                _ => (None, None),
            };
            changed |= index.set_script_context(level, schema);
        }
        if changed {
            self.state.engine.analysis_cache = None;
        }
    }
}

/// The schema unqualified names resolve to from a target, as the explorer
/// names it. `None` follows the connection.
pub(super) fn effective_schema(
    db_type: Option<DatabaseType>,
    target: &QueryTarget,
) -> Option<String> {
    target.qualified_schema().or_else(|| {
        let database = target.database.as_ref()?;
        Some(match db_type {
            Some(DatabaseType::SqlServer) => format!("{database}.dbo"),
            _ => format!("{database}.public"),
        })
    })
}

/// Key a script's settings are remembered under: its path, or its name while
/// it has not been saved.
pub(super) fn script_key<'a>(name: &'a str, file_path: Option<&'a str>) -> &'a str {
    file_path.map_or(name, |fp| fp.strip_suffix(".sql").unwrap_or(fp))
}
