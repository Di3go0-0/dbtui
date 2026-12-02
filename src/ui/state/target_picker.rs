//! The picker of where a script runs: connections on the left, and what the
//! highlighted one offers — databases, schemas, or both — to the right.

use super::{AppState, ConnStatus, TreeNode};
use crate::core::models::{DatabaseType, QueryTarget};

/// Columns the picker can show at once.
pub const MAX_COLUMNS: usize = 3;

pub struct TargetPicker {
    /// Saved connections, in the order listed.
    pub connections: Vec<String>,
    pub column: usize,
    cursors: [usize; MAX_COLUMNS],
    /// Narrows the focused column.
    pub filter: String,
    /// The filter is being typed.
    pub filtering: bool,
}

/// One column, as it stands now: its list fills in as metadata arrives.
pub struct TargetColumn {
    pub title: &'static str,
    pub items: Vec<String>,
    /// Shown while there are no items.
    pub hint: &'static str,
}

impl TargetPicker {
    pub fn new(connections: Vec<String>) -> Self {
        Self {
            connections,
            column: 0,
            cursors: [0; MAX_COLUMNS],
            filter: String::new(),
            filtering: false,
        }
    }

    pub fn cursor(&self, column: usize) -> usize {
        self.cursors.get(column).copied().unwrap_or(0)
    }

    fn set_cursor(&mut self, column: usize, to: usize) {
        if let Some(cursor) = self.cursors.get_mut(column) {
            *cursor = to;
        }
        // What is to the right belongs to the row that was highlighted.
        for cursor in self.cursors.iter_mut().skip(column + 1) {
            *cursor = 0;
        }
    }

    fn passes(&self, column: usize, item: &str) -> bool {
        column != self.column
            || self.filter.is_empty()
            || item.to_lowercase().contains(&self.filter.to_lowercase())
    }
}

impl AppState {
    /// Columns of the open picker, left to right.
    pub fn target_columns(&self) -> Vec<TargetColumn> {
        let Some(picker) = &self.dialogs.target_picker else {
            return Vec::new();
        };
        let mut columns = vec![TargetColumn {
            title: "Connections",
            items: picker.connections.clone(),
            hint: "no connections",
        }];
        self.keep_filtered(picker, 0, &mut columns);
        let Some(conn) = columns[0].items.get(picker.cursor(0)).cloned() else {
            return columns;
        };

        let db_type = self.target_db_type(&conn);
        let status = self.conn_status(&conn);
        let hint = match status {
            Some(ConnStatus::Connected) => "loading...",
            Some(ConnStatus::Connecting) => "connecting...",
            Some(ConnStatus::Failed) => "connection failed",
            _ => "l: connect",
        };
        let catalogs = self.catalog_names_for_conn(&conn);
        if !has_schemas_in_databases(db_type) || (catalogs.is_empty() && self.has_schemas(&conn)) {
            columns.push(TargetColumn {
                title: match db_type {
                    Some(DatabaseType::MySQL) => "Databases",
                    _ => "Schemas",
                },
                items: self.schema_names(&conn),
                hint,
            });
            self.keep_filtered(picker, 1, &mut columns);
            return columns;
        }

        columns.push(TargetColumn {
            title: "Databases",
            items: catalogs,
            hint,
        });
        self.keep_filtered(picker, 1, &mut columns);
        let (mut schemas, mut hint) = (Vec::new(), "");
        if let Some(database) = columns[1].items.get(picker.cursor(1)) {
            schemas = self
                .engine
                .metadata_indexes
                .get(&conn)
                .map(|idx| idx.schemas_in_catalog(database))
                .unwrap_or_default()
                .into_iter()
                .map(str::to_string)
                .collect();
            schemas.sort_by_key(|s| s.to_lowercase());
            hint = if picker.column == 2 {
                "loading..."
            } else {
                "l: load"
            };
        }
        columns.push(TargetColumn {
            title: "Schemas",
            items: schemas,
            hint,
        });
        self.keep_filtered(picker, 2, &mut columns);
        columns
    }

    fn keep_filtered(&self, picker: &TargetPicker, column: usize, columns: &mut [TargetColumn]) {
        if let Some(c) = columns.get_mut(column) {
            c.items.retain(|item| picker.passes(column, item));
            if !picker.filter.is_empty() && column == picker.column && c.items.is_empty() {
                c.hint = "no match";
            }
        }
    }

    /// The connection highlighted in the picker, and the database or schema
    /// as far right as the focused column goes.
    pub fn highlighted_target(&self) -> Option<(String, QueryTarget)> {
        let picker = self.dialogs.target_picker.as_ref()?;
        let columns = self.target_columns();
        let item = |column: usize| -> Option<String> {
            columns
                .get(column)?
                .items
                .get(picker.cursor(column))
                .cloned()
        };
        let conn = item(0)?;
        let target = match (picker.column, columns.len()) {
            (0, _) => QueryTarget::default(),
            (1, 2) => QueryTarget::from_schema(&item(1)?, false),
            (1, _) => QueryTarget::database(item(1)?),
            _ => QueryTarget {
                database: Some(item(1)?),
                schema: Some(item(2)?),
            },
        };
        Some((conn, target))
    }

    pub fn move_target_cursor(&mut self, down: bool) {
        let columns = self.target_columns();
        let Some(picker) = self.dialogs.target_picker.as_mut() else {
            return;
        };
        let column = picker.column;
        let count = columns.get(column).map_or(0, |c| c.items.len());
        let cursor = picker.cursor(column);
        let to = if down {
            (cursor + 1).min(count.saturating_sub(1))
        } else {
            cursor.saturating_sub(1)
        };
        if to != cursor {
            picker.set_cursor(column, to);
        }
    }

    /// Focus the column to the left or right. A filter belongs to the column
    /// it was typed in: leaving drops it, with the cursor kept on its row.
    pub fn focus_target_column(&mut self, right: bool) {
        let before = self.target_columns();
        let Some(picker) = self.dialogs.target_picker.as_ref() else {
            return;
        };
        let column = picker.column;
        let to = if right {
            (column + 1).min(before.len().saturating_sub(1))
        } else {
            column.saturating_sub(1)
        };
        let highlighted = before
            .get(column)
            .and_then(|c| c.items.get(picker.cursor(column)))
            .cloned();
        // Nothing highlighted, nothing to its right.
        if to == column || (right && highlighted.is_none()) {
            return;
        }
        self.clear_target_filter();
        if let Some(picker) = self.dialogs.target_picker.as_mut() {
            picker.column = to;
        }
    }

    /// Drop the filter, keeping the highlighted row highlighted.
    pub fn clear_target_filter(&mut self) {
        let before = self.target_columns();
        let Some(picker) = self.dialogs.target_picker.as_mut() else {
            return;
        };
        picker.filtering = false;
        if picker.filter.is_empty() {
            return;
        }
        let column = picker.column;
        let highlighted = before
            .get(column)
            .and_then(|c| c.items.get(picker.cursor(column)))
            .cloned();
        picker.filter.clear();
        let after = self.target_columns();
        if let Some(to) = highlighted.and_then(|name| {
            after
                .get(column)?
                .items
                .iter()
                .position(|item| *item == name)
        }) && let Some(picker) = self.dialogs.target_picker.as_mut()
            && picker.cursor(column) != to
        {
            picker.set_cursor(column, to);
        }
    }

    /// Change the filter text; the first match becomes the highlighted row.
    pub fn edit_target_filter(&mut self, edit: impl FnOnce(&mut String)) {
        if let Some(picker) = self.dialogs.target_picker.as_mut() {
            edit(&mut picker.filter);
            let column = picker.column;
            picker.set_cursor(column, 0);
        }
    }

    /// Put the picker on a connection and target, as far as they are listed.
    pub fn select_target(&mut self, conn: &str, target: &QueryTarget) {
        let names = [
            Some(conn.to_string()),
            target.database.clone().or_else(|| target.schema.clone()),
            target.database.as_ref().and(target.schema.clone()),
        ];
        for (column, name) in names.into_iter().enumerate() {
            let Some(name) = name else { return };
            let Some(at) = self
                .target_columns()
                .get(column)
                .and_then(|c| c.items.iter().position(|i| i.eq_ignore_ascii_case(&name)))
            else {
                return;
            };
            if let Some(picker) = self.dialogs.target_picker.as_mut() {
                picker.set_cursor(column, at);
                picker.column = column;
            }
        }
    }

    pub fn conn_status(&self, conn: &str) -> Option<&ConnStatus> {
        self.sidebar.tree.iter().find_map(|node| match node {
            TreeNode::Connection { name, status, .. } if name == conn => Some(status),
            _ => None,
        })
    }

    /// Engine of a connection, connected or not.
    pub fn target_db_type(&self, conn: &str) -> Option<DatabaseType> {
        self.dialogs
            .saved_connections
            .iter()
            .find(|c| c.name == conn)
            .map(|c| c.db_type)
            .or_else(|| self.db_type_of(conn))
    }

    /// What a script aimed at `target` is aimed at, in words: its level and
    /// name (`database Sales`), or just `connection`.
    pub fn describe_target(&self, conn: &str, target: &QueryTarget) -> (&'static str, String) {
        let level = if target.is_connection() {
            "connection"
        } else if target.schema.is_none() || self.target_db_type(conn) == Some(DatabaseType::MySQL)
        {
            "database"
        } else {
            "schema"
        };
        (level, target.to_string())
    }

    /// How a table is written from a target: what completion will insert.
    pub fn naming_example(&self, conn: &str, target: &QueryTarget) -> &'static str {
        match (self.target_db_type(conn), target) {
            (_, t) if t.schema.is_some() => "table",
            (_, t) if t.database.is_some() => "schema.table",
            (Some(DatabaseType::SqlServer), _) => "database.schema.table",
            (Some(DatabaseType::MySQL), _) => "database.table",
            _ => "schema.table",
        }
    }

    fn schema_names(&self, conn: &str) -> Vec<String> {
        let mut names: Vec<String> = self
            .engine
            .metadata_indexes
            .get(conn)
            .map(|idx| idx.all_schemas().iter().map(|s| s.to_string()).collect())
            .unwrap_or_default();
        names.sort_by_key(|s| s.to_lowercase());
        names
    }

    fn has_schemas(&self, conn: &str) -> bool {
        self.engine
            .metadata_indexes
            .get(conn)
            .is_some_and(|idx| !idx.all_schemas().is_empty())
    }
}

/// Engines whose connections hold databases that hold schemas.
fn has_schemas_in_databases(db_type: Option<DatabaseType>) -> bool {
    matches!(
        db_type,
        Some(DatabaseType::SqlServer | DatabaseType::PostgreSQL)
    )
}
