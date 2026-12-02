use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use crate::core::models::{Column, PackageContent, QueryResult};
use crate::core::virtual_fs::SyncState;
use vimltui::VimEditor;
use vimltui::VimModeConfig;

/// A single cell modification
pub struct CellEdit {
    pub col: usize,
    #[allow(dead_code)]
    pub original: String,
    pub value: String,
}

/// Pending change on a row
pub enum RowChange {
    Modified { edits: Vec<CellEdit> },
    New { values: Vec<String> },
    Deleted,
}

/// Unique identifier for each open tab
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TabId(pub u64);

/// Which sub-pane has focus in a script split view
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubFocus {
    Editor,    // The main script editor (top)
    Results,   // The data grid or error editor (bottom-left for errors)
    QueryView, // The query editor in error view (bottom-right)
}

/// A single result tab inside a script tab
pub struct ResultTab {
    pub label: String,
    pub result: QueryResult,
    pub error_editor: Option<VimEditor>, // Read-only vim for error message
    pub query_editor: Option<VimEditor>, // Read-only vim for the failed SQL query
    pub scroll_row: usize,
    pub selected_row: usize,
    pub selected_col: usize,
    pub visible_height: usize,
    pub selection_anchor: Option<(usize, usize)>,
    pub on_header: bool,
    pub anchor_on_header: bool,

    // --- Execution history / auto-refresh (features A, B, F) ---
    /// How many times this result tab has been populated (>=1 after first
    /// batch). Incremented each time the tab is replaced in place via
    /// \`<leader>Enter\` so the user can see the run counter climb.
    pub run_count: usize,
    /// Wall-clock timestamp of the most recent successful populate. Shown
    /// in the result tab bar label as \`HH:MM:SS\`.
    pub last_run_at: Option<std::time::SystemTime>,
    /// Set each time the result tab is replaced or first populated.
    /// Used by the renderer for a short border flash that signals
    /// "fresh data just arrived" — the flash fades after ~400ms.
    pub flashed_at: Option<std::time::Instant>,
    /// Source SQL that produced this result. Stored so the auto-refresh
    /// / manual-refresh features can re-run the exact same query without
    /// having to re-read it from the editor buffer (which may have been
    /// edited since). Empty for error tabs.
    #[allow(dead_code)] // consumed by the upcoming auto-refresh feature (F)
    pub source_query: String,
    /// Line number in the editor where \`source_query\` starts. Used so a
    /// refresh that errors can still place its gutter sign on the right
    /// line.
    #[allow(dead_code)] // consumed by the upcoming auto-refresh feature (F)
    pub source_start_line: usize,
    /// When set, the main loop re-executes \`source_query\` every
    /// \`auto_refresh.interval\` and updates this result tab in place.
    #[allow(dead_code)] // consumed by the upcoming auto-refresh feature (F)
    pub auto_refresh: Option<AutoRefresh>,
}

/// Auto-refresh state for a single result tab.
#[derive(Debug, Clone)]
pub struct AutoRefresh {
    /// Interval between re-executes.
    #[allow(dead_code)] // consumed by the upcoming auto-refresh feature (F)
    pub interval: std::time::Duration,
    /// Wall-clock instant when the next refresh should fire. The main
    /// event loop polls this from the active tab and dispatches a
    /// re-execute when \`Instant::now() >= next_at\`.
    #[allow(dead_code)] // consumed by the upcoming auto-refresh feature (F)
    pub next_at: std::time::Instant,
    /// True while a refresh-triggered query is in flight. Prevents
    /// re-entrancy if a refresh takes longer than the interval.
    #[allow(dead_code)] // consumed by the upcoming auto-refresh feature (F)
    pub in_flight: bool,
}

impl ResultTab {
    /// Build a fresh data (non-error) result tab. Initialises all the
    /// history / auto-refresh fields to their "first run" state.
    pub fn new_data(
        label: String,
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
        source_query: String,
        source_start_line: usize,
    ) -> Self {
        Self {
            label,
            result: QueryResult {
                columns,
                rows,
                elapsed: None,
            },
            error_editor: None,
            query_editor: None,
            scroll_row: 0,
            selected_row: 0,
            selected_col: 0,
            visible_height: 20,
            selection_anchor: None,
            on_header: false,
            anchor_on_header: false,
            run_count: 1,
            last_run_at: Some(std::time::SystemTime::now()),
            flashed_at: Some(std::time::Instant::now()),
            source_query,
            source_start_line,
            auto_refresh: None,
        }
    }

    /// Build an error result tab: the message on the left, the SQL that
    /// failed on the right, both read-only.
    pub fn new_error(label: String, message: &str, query: &str, source_start_line: usize) -> Self {
        let read_only = |text: &str| {
            let mut editor = VimEditor::new(text, vimltui::VimModeConfig::read_only());
            editor.mode = vimltui::VimMode::Normal;
            editor
        };
        Self {
            error_editor: Some(read_only(message)),
            query_editor: Some(read_only(query)),
            ..Self::new_data(label, vec![], vec![], query.to_string(), source_start_line)
        }
    }
}

/// What kind of item a tab represents
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabKind {
    Script {
        file_path: Option<String>,
        name: String,
        conn_name: Option<String>,
        /// Schema this script runs against, overriding the connection's
        /// current schema. `None` follows the connection.
        schema: Option<String>,
    },
    Table {
        conn_name: String,
        schema: String,
        table: String,
    },
    Package {
        conn_name: String,
        schema: String,
        name: String,
    },
    Function {
        conn_name: String,
        schema: String,
        name: String,
    },
    Procedure {
        conn_name: String,
        schema: String,
        name: String,
    },
    DbType {
        conn_name: String,
        schema: String,
        name: String,
    },
    Trigger {
        conn_name: String,
        schema: String,
        name: String,
    },
    /// Entity-relationship diagram of a schema.
    Diagram { conn_name: String, schema: String },
}

impl TabKind {
    pub fn display_name(&self) -> &str {
        match self {
            TabKind::Script { name, .. } => name,
            TabKind::Table { table, .. } => table,
            TabKind::Package { name, .. } => name,
            TabKind::Function { name, .. } => name,
            TabKind::Procedure { name, .. } => name,
            TabKind::DbType { name, .. } => name,
            TabKind::Trigger { name, .. } => name,
            TabKind::Diagram { schema, .. } => schema,
        }
    }

    pub fn kind_label(&self) -> &str {
        match self {
            TabKind::Script { .. } => "script",
            TabKind::Table { .. } => "table",
            TabKind::Package { .. } => "package",
            TabKind::Function { .. } => "function",
            TabKind::Procedure { .. } => "procedure",
            TabKind::DbType { .. } => "type",
            TabKind::Trigger { .. } => "trigger",
            TabKind::Diagram { .. } => "diagram",
        }
    }

    pub fn conn_name(&self) -> Option<&str> {
        match self {
            TabKind::Script { conn_name, .. } => conn_name.as_deref(),
            TabKind::Table { conn_name, .. } => Some(conn_name),
            TabKind::Package { conn_name, .. } => Some(conn_name),
            TabKind::Function { conn_name, .. } => Some(conn_name),
            TabKind::Procedure { conn_name, .. } => Some(conn_name),
            TabKind::DbType { conn_name, .. } => Some(conn_name),
            TabKind::Trigger { conn_name, .. } => Some(conn_name),
            TabKind::Diagram { conn_name, .. } => Some(conn_name),
        }
    }

    /// True for tabs holding the source of a stored object (PL/SQL and the
    /// like), which the local SQL parser cannot check.
    pub fn is_source_object(&self) -> bool {
        matches!(
            self,
            TabKind::Package { .. }
                | TabKind::Function { .. }
                | TabKind::Procedure { .. }
                | TabKind::DbType { .. }
                | TabKind::Trigger { .. }
        )
    }

    /// The script's per-tab schema override, if one is set.
    pub fn schema_override(&self) -> Option<&str> {
        match self {
            TabKind::Script { schema, .. } => schema.as_deref(),
            _ => None,
        }
    }

    /// The schema unqualified names in this tab's editor resolve to, when it
    /// is not the connection's: a script's override, or the schema a stored
    /// object lives in.
    pub fn context_schema(&self) -> Option<&str> {
        match self {
            TabKind::Package { schema, .. }
            | TabKind::Function { schema, .. }
            | TabKind::Procedure { schema, .. }
            | TabKind::DbType { schema, .. }
            | TabKind::Trigger { schema, .. } => Some(schema),
            _ => self.schema_override(),
        }
    }

    pub fn icon(&self) -> &str {
        match self {
            TabKind::Script { .. } => "S",
            TabKind::Table { .. } => "T",
            TabKind::Package { .. } => "P",
            TabKind::Function { .. } => "\u{03bb}",  // λ
            TabKind::Procedure { .. } => "\u{0192}", // ƒ
            TabKind::DbType { .. } => "\u{22a4}",    // ⊤
            TabKind::Trigger { .. } => "\u{26a1}",   // ⚡
            TabKind::Diagram { .. } => "\u{25c7}",   // ◇
        }
    }

    /// Check if two TabKinds refer to the same object (for deduplication)
    pub fn same_object(&self, other: &TabKind) -> bool {
        match (self, other) {
            (
                TabKind::Table {
                    conn_name: c1,
                    schema: s1,
                    table: t1,
                },
                TabKind::Table {
                    conn_name: c2,
                    schema: s2,
                    table: t2,
                },
            ) => c1 == c2 && s1 == s2 && t1 == t2,
            (
                TabKind::Package {
                    conn_name: c1,
                    schema: s1,
                    name: n1,
                },
                TabKind::Package {
                    conn_name: c2,
                    schema: s2,
                    name: n2,
                },
            ) => c1 == c2 && s1 == s2 && n1 == n2,
            (
                TabKind::Function {
                    conn_name: c1,
                    schema: s1,
                    name: n1,
                },
                TabKind::Function {
                    conn_name: c2,
                    schema: s2,
                    name: n2,
                },
            ) => c1 == c2 && s1 == s2 && n1 == n2,
            (
                TabKind::Procedure {
                    conn_name: c1,
                    schema: s1,
                    name: n1,
                },
                TabKind::Procedure {
                    conn_name: c2,
                    schema: s2,
                    name: n2,
                },
            ) => c1 == c2 && s1 == s2 && n1 == n2,
            (
                TabKind::DbType {
                    conn_name: c1,
                    schema: s1,
                    name: n1,
                },
                TabKind::DbType {
                    conn_name: c2,
                    schema: s2,
                    name: n2,
                },
            ) => c1 == c2 && s1 == s2 && n1 == n2,
            (
                TabKind::Trigger {
                    conn_name: c1,
                    schema: s1,
                    name: n1,
                },
                TabKind::Trigger {
                    conn_name: c2,
                    schema: s2,
                    name: n2,
                },
            ) => c1 == c2 && s1 == s2 && n1 == n2,
            (TabKind::Script { name: n1, .. }, TabKind::Script { name: n2, .. }) => n1 == n2,
            (
                TabKind::Diagram {
                    conn_name: c1,
                    schema: s1,
                },
                TabKind::Diagram {
                    conn_name: c2,
                    schema: s2,
                },
            ) => c1 == c2 && s1 == s2,
            _ => false,
        }
    }
}

/// Sub-views available within each tab kind
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubView {
    // Table
    TableData,
    TableProperties,
    TableRelations,
    TableDDL,
    // Package
    PackageBody,
    PackageDeclaration,
    PackageFunctions,
    PackageProcedures,
    // Type
    TypeAttributes,
    TypeMethods,
    TypeDeclaration,
    TypeBody,
    // Trigger
    TriggerColumns,
    TriggerDeclaration,
}

impl SubView {
    pub fn label(&self) -> &str {
        match self {
            SubView::TableData => "Data",
            SubView::TableProperties => "Properties",
            SubView::TableRelations => "Relations",
            SubView::TableDDL => "DDL",
            SubView::PackageBody => "Body",
            SubView::PackageDeclaration => "Declaration",
            SubView::PackageFunctions => "Functions",
            SubView::PackageProcedures => "Procedures",
            SubView::TypeAttributes => "Attributes",
            SubView::TypeMethods => "Methods",
            SubView::TypeDeclaration => "Declaration",
            SubView::TypeBody => "Body",
            SubView::TriggerColumns => "Columns",
            SubView::TriggerDeclaration => "Declaration",
        }
    }
}

/// A workspace tab with all its state
pub struct WorkspaceTab {
    pub id: TabId,
    pub kind: TabKind,
    pub active_sub_view: Option<SubView>,

    // --- Table / Grid state ---
    pub query_result: Option<QueryResult>, // Active grid data (swapped by sub-view)
    pub table_data_result: Option<QueryResult>, // Original table data (preserved across sub-view switches)
    pub columns: Vec<Column>,
    /// View state of a diagram tab, or of a table tab's Relations view
    /// (the table with its neighbours), created when first shown.
    pub diagram: Option<Box<crate::ui::diagram::DiagramState>>,
    pub result_tabs: Vec<ResultTab>, // Script result tabs
    pub active_result_idx: usize,    // Which result tab is active
    pub grid_scroll_row: usize,
    pub grid_scroll_col: usize,
    pub grid_selected_row: usize,
    pub grid_selected_col: usize,
    pub grid_visible_height: usize,
    pub grid_selection_anchor: Option<(usize, usize)>, // (row, col) where visual selection started
    pub grid_visual_mode: bool,                        // true = visual selection active
    pub grid_on_header: bool,                          // true = cursor is on the header row
    /// True when visual mode was entered while the cursor was on the header
    /// row, so yank should prepend the column names to the selected rows.
    pub grid_anchor_on_header: bool,
    pub grid_focused: bool, // legacy: true if any bottom pane has focus
    pub streaming: bool,    // true while query is streaming batches
    pub streaming_since: Option<std::time::Instant>, // when streaming started
    pub streaming_abort: Option<tokio::task::AbortHandle>, // abort handle for cancellation
    /// True between Execute dispatch and the arrival of the first
    /// `QueryBatch`. Lets the batch handler distinguish "first batch of a
    /// fresh query → create/replace the active result tab" from
    /// "continuing the current stream → append rows to it". Cleared as
    /// soon as the first batch is processed.
    pub first_batch_pending: bool,
    /// SQL text + start line of the currently-executing query. Set at
    /// Execute dispatch time and consumed by the QueryBatch handler on
    /// the first batch (it's copied into the result tab's
    /// `source_query` so features like auto-refresh can re-run it).
    /// Cleared when the query finishes or is cancelled.
    pub pending_query: Option<(String, usize)>,
    /// Identity of the query run this tab currently accepts results from.
    /// Every `QueryBatch` / `QueryFailed` carries the id it was started with;
    /// one that no longer matches belongs to a superseded or cancelled run
    /// and is dropped instead of being mixed into the newer result.
    pub query_run_id: u64,
    /// Result tab the current run writes into, fixed when the run starts so
    /// switching result tabs mid-stream cannot redirect its rows. `None`
    /// means the run opens a new result tab on its first batch.
    pub run_result_idx: Option<usize>,
    /// Errors the server reported for this tab's buffer: the position of a
    /// failed statement, or the lines of a failed compile. Kept on the tab so
    /// they survive switching away and back, and dropped as soon as the
    /// buffer is edited or the statement runs clean.
    pub server_diagnostics: Vec<crate::ui::diagnostics::Diagnostic>,
    /// Sub-view `server_diagnostics` belong to (a package's declaration or
    /// body). `None` is the tab's main editor.
    pub server_diagnostics_view: Option<SubView>,
    pub sub_focus: SubFocus, // which sub-pane has focus
    pub ddl_editor: Option<VimEditor>,

    // --- Inline editing state ---
    pub grid_error_editor: Option<VimEditor>, // read-only error message pane
    pub grid_query_editor: Option<VimEditor>, // read-only failed SQL pane
    pub grid_changes: HashMap<usize, RowChange>, // pending changes keyed by row index
    pub grid_editing: Option<(usize, usize)>, // (row, col) being edited inline
    pub grid_edit_buffer: String,             // text buffer for inline editing
    pub grid_edit_cursor: usize,              // cursor position in edit buffer

    // --- Package state ---
    pub package_content: Option<PackageContent>,
    pub body_editor: Option<VimEditor>,
    pub decl_editor: Option<VimEditor>,
    pub package_functions: Vec<String>,
    pub package_procedures: Vec<String>,
    pub package_list_cursor: usize,

    // --- Type state ---
    pub type_attributes: Option<QueryResult>,
    pub type_methods: Option<QueryResult>,

    // --- Trigger state ---
    pub trigger_columns: Option<QueryResult>,

    // --- Script / Function / Procedure state ---
    pub editor: Option<VimEditor>,

    // --- Diff signs: original content for comparison ---
    pub original_decl: Option<String>,
    pub original_body: Option<String>,
    pub original_source: Option<String>,

    /// Hash of the last saved/opened content — used to detect when edits revert
    /// to the original state so we can clear the modified flag.
    pub saved_content_hash: u64,

    // --- VFS sync state (updated by App from VFS) ---
    pub sync_state: Option<SyncState>,
}

impl WorkspaceTab {
    pub fn new_script(
        id: TabId,
        name: String,
        file_path: Option<String>,
        conn_name: Option<String>,
        schema: Option<String>,
    ) -> Self {
        Self {
            id,
            kind: TabKind::Script {
                file_path,
                name,
                conn_name,
                schema,
            },
            active_sub_view: None,
            editor: Some(VimEditor::new_empty(VimModeConfig::default())),
            ..Self::empty(id)
        }
    }

    pub fn new_table(id: TabId, conn_name: String, schema: String, table: String) -> Self {
        Self {
            id,
            kind: TabKind::Table {
                conn_name,
                schema,
                table,
            },
            active_sub_view: Some(SubView::TableData),
            ddl_editor: Some(VimEditor::new_empty(VimModeConfig::read_only())),
            ..Self::empty(id)
        }
    }

    pub fn new_package(id: TabId, conn_name: String, schema: String, name: String) -> Self {
        Self {
            id,
            kind: TabKind::Package {
                conn_name,
                schema,
                name,
            },
            active_sub_view: Some(SubView::PackageDeclaration),
            decl_editor: Some(VimEditor::new_empty(VimModeConfig::default())),
            body_editor: Some(VimEditor::new_empty(VimModeConfig::default())),
            ..Self::empty(id)
        }
    }

    pub fn new_function(id: TabId, conn_name: String, schema: String, name: String) -> Self {
        Self {
            id,
            kind: TabKind::Function {
                conn_name,
                schema,
                name,
            },
            active_sub_view: None,
            editor: Some(VimEditor::new_empty(VimModeConfig::default())),
            ..Self::empty(id)
        }
    }

    pub fn new_procedure(id: TabId, conn_name: String, schema: String, name: String) -> Self {
        Self {
            id,
            kind: TabKind::Procedure {
                conn_name,
                schema,
                name,
            },
            active_sub_view: None,
            editor: Some(VimEditor::new_empty(VimModeConfig::default())),
            ..Self::empty(id)
        }
    }

    pub fn new_db_type(id: TabId, conn_name: String, schema: String, name: String) -> Self {
        Self {
            id,
            kind: TabKind::DbType {
                conn_name,
                schema,
                name,
            },
            active_sub_view: Some(SubView::TypeAttributes),
            decl_editor: Some(VimEditor::new_empty(VimModeConfig::read_only())),
            body_editor: Some(VimEditor::new_empty(VimModeConfig::read_only())),
            ..Self::empty(id)
        }
    }

    pub fn new_trigger(id: TabId, conn_name: String, schema: String, name: String) -> Self {
        Self {
            id,
            kind: TabKind::Trigger {
                conn_name,
                schema,
                name,
            },
            active_sub_view: Some(SubView::TriggerColumns),
            decl_editor: Some(VimEditor::new_empty(VimModeConfig::read_only())),
            ..Self::empty(id)
        }
    }

    pub fn new_diagram(id: TabId, conn_name: String, schema: String) -> Self {
        Self {
            id,
            kind: TabKind::Diagram {
                conn_name,
                schema: schema.clone(),
            },
            active_sub_view: None,
            diagram: Some(Box::new(crate::ui::diagram::DiagramState::new(
                schema, None,
            ))),
            ..Self::empty(id)
        }
    }

    /// Create a fresh independent copy of this tab with a new TabId, used by tab group splits.
    /// For scripts, copies the editor content. For other types, creates a blank instance
    /// (will need to reload data from DB on access).
    pub fn clone_for_split(&self, new_id: TabId) -> Self {
        let mut tab = match &self.kind {
            TabKind::Script {
                file_path,
                name,
                conn_name,
                schema,
            } => Self::new_script(
                new_id,
                name.clone(),
                file_path.clone(),
                conn_name.clone(),
                schema.clone(),
            ),
            TabKind::Table {
                conn_name,
                schema,
                table,
            } => Self::new_table(new_id, conn_name.clone(), schema.clone(), table.clone()),
            TabKind::Package {
                conn_name,
                schema,
                name,
            } => Self::new_package(new_id, conn_name.clone(), schema.clone(), name.clone()),
            TabKind::Function {
                conn_name,
                schema,
                name,
            } => Self::new_function(new_id, conn_name.clone(), schema.clone(), name.clone()),
            TabKind::Procedure {
                conn_name,
                schema,
                name,
            } => Self::new_procedure(new_id, conn_name.clone(), schema.clone(), name.clone()),
            TabKind::DbType {
                conn_name,
                schema,
                name,
            } => Self::new_db_type(new_id, conn_name.clone(), schema.clone(), name.clone()),
            TabKind::Trigger {
                conn_name,
                schema,
                name,
            } => Self::new_trigger(new_id, conn_name.clone(), schema.clone(), name.clone()),
            TabKind::Diagram { conn_name, schema } => {
                Self::new_diagram(new_id, conn_name.clone(), schema.clone())
            }
        };

        // For scripts, copy editor content so the user sees the same code in both halves
        if matches!(self.kind, TabKind::Script { .. })
            && let Some(src_editor) = &self.editor
            && let Some(dst_editor) = tab.editor.as_mut()
        {
            dst_editor.set_content(&src_editor.content());
            dst_editor.modified = src_editor.modified;
        }

        tab
    }

    fn empty(id: TabId) -> Self {
        Self {
            id,
            kind: TabKind::Script {
                file_path: None,
                name: String::new(),
                conn_name: None,
                schema: None,
            },
            active_sub_view: None,
            query_result: None,
            table_data_result: None,
            columns: Vec::new(),
            diagram: None,
            result_tabs: Vec::new(),
            active_result_idx: 0,
            grid_scroll_row: 0,
            grid_scroll_col: 0,
            grid_selected_row: 0,
            grid_selected_col: 0,
            grid_visible_height: 20,
            grid_selection_anchor: None,
            grid_visual_mode: false,
            grid_on_header: false,
            grid_anchor_on_header: false,
            grid_focused: false,
            streaming: false,
            streaming_since: None,
            streaming_abort: None,
            first_batch_pending: false,
            pending_query: None,
            query_run_id: 0,
            run_result_idx: None,
            server_diagnostics: Vec::new(),
            server_diagnostics_view: None,
            sub_focus: SubFocus::Editor,
            ddl_editor: None,
            grid_error_editor: None,
            grid_query_editor: None,
            grid_changes: HashMap::new(),
            grid_editing: None,
            grid_edit_buffer: String::new(),
            grid_edit_cursor: 0,
            package_content: None,
            body_editor: None,
            decl_editor: None,
            package_functions: Vec::new(),
            package_procedures: Vec::new(),
            package_list_cursor: 0,
            type_attributes: None,
            type_methods: None,
            trigger_columns: None,
            editor: None,
            original_decl: None,
            original_body: None,
            original_source: None,
            saved_content_hash: 0,
            sync_state: None,
        }
    }

    /// Get available sub-views for this tab kind
    pub fn available_sub_views(&self) -> Vec<SubView> {
        match &self.kind {
            TabKind::Table { .. } => vec![
                SubView::TableData,
                SubView::TableProperties,
                SubView::TableRelations,
                SubView::TableDDL,
            ],
            TabKind::Package { .. } => vec![
                SubView::PackageDeclaration,
                SubView::PackageBody,
                SubView::PackageFunctions,
                SubView::PackageProcedures,
            ],
            TabKind::DbType { .. } => vec![
                SubView::TypeAttributes,
                SubView::TypeMethods,
                SubView::TypeDeclaration,
                SubView::TypeBody,
            ],
            TabKind::Trigger { .. } => vec![SubView::TriggerColumns, SubView::TriggerDeclaration],
            TabKind::Script { .. }
            | TabKind::Function { .. }
            | TabKind::Procedure { .. }
            | TabKind::Diagram { .. } => vec![],
        }
    }

    /// Cycle to next sub-view
    pub fn next_sub_view(&mut self) {
        let views = self.available_sub_views();
        if views.len() <= 1 {
            return;
        }
        if let Some(current) = &self.active_sub_view
            && let Some(idx) = views.iter().position(|v| v == current)
        {
            self.active_sub_view = Some(views[(idx + 1) % views.len()].clone());
        }
    }

    /// Cycle to previous sub-view
    pub fn prev_sub_view(&mut self) {
        let views = self.available_sub_views();
        if views.len() <= 1 {
            return;
        }
        if let Some(current) = &self.active_sub_view
            && let Some(idx) = views.iter().position(|v| v == current)
        {
            let prev = if idx == 0 { views.len() - 1 } else { idx - 1 };
            self.active_sub_view = Some(views[prev].clone());
        }
    }

    /// Sync query_result with the correct data source for Type/Trigger sub-views.
    /// This allows the data grid to work with h/j/k/l navigation, visual selection, copy.
    pub fn sync_grid_for_subview(&mut self) {
        // When switching to a non-Data sub-view, preserve the original table data
        if self.table_data_result.is_none()
            && self.query_result.is_some()
            && !matches!(self.active_sub_view, Some(SubView::TableData))
        {
            self.table_data_result = self.query_result.clone();
        }

        let reset_grid = |s: &mut Self| {
            s.grid_selected_row = 0;
            s.grid_selected_col = 0;
            s.grid_scroll_row = 0;
            s.grid_scroll_col = 0;
            s.grid_on_header = true;
            s.grid_visual_mode = false;
            s.grid_selection_anchor = None;
        };

        match &self.active_sub_view {
            Some(SubView::TableData) => {
                // Restore original table data
                if let Some(data) = self.table_data_result.take() {
                    self.query_result = Some(data);
                }
                reset_grid(self);
            }
            Some(SubView::TypeAttributes) => {
                self.query_result = self.type_attributes.clone();
                reset_grid(self);
            }
            Some(SubView::TypeMethods) => {
                self.query_result = self.type_methods.clone();
                reset_grid(self);
            }
            Some(SubView::TriggerColumns) => {
                self.query_result = self.trigger_columns.clone();
                reset_grid(self);
            }
            Some(SubView::TableProperties) => {
                self.query_result = Some(QueryResult {
                    columns: vec![
                        "Column".to_string(),
                        "Type".to_string(),
                        "Nullable".to_string(),
                        "PK".to_string(),
                    ],
                    rows: self
                        .columns
                        .iter()
                        .map(|col| {
                            vec![
                                col.name.clone(),
                                col.data_type.clone(),
                                if col.nullable {
                                    "YES".to_string()
                                } else {
                                    "NO".to_string()
                                },
                                if col.is_primary_key {
                                    "\u{2713}".to_string()
                                } else {
                                    String::new()
                                },
                            ]
                        })
                        .collect(),
                    elapsed: None,
                });
                reset_grid(self);
            }
            _ => {}
        }
    }

    /// Connection and schema of the diagram this tab can show: its own for
    /// a diagram tab, the table's for a table tab.
    pub fn diagram_context(&self) -> Option<(&str, &str)> {
        match &self.kind {
            TabKind::Diagram { conn_name, schema } => Some((conn_name, schema)),
            TabKind::Table {
                conn_name, schema, ..
            } => Some((conn_name, schema)),
            _ => None,
        }
    }

    /// True while a diagram is on screen: a diagram tab, or a table tab on
    /// its Relations view.
    pub fn shows_diagram(&self) -> bool {
        match &self.kind {
            TabKind::Diagram { .. } => true,
            TabKind::Table { .. } => self.active_sub_view == Some(SubView::TableRelations),
            _ => false,
        }
    }

    /// Compute a hash of the given content for modified-state tracking.
    pub fn content_hash(content: &str) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        content.hash(&mut hasher);
        hasher.finish()
    }

    /// Snapshot the current editor content as the "saved" baseline.
    /// Call this after opening or saving a script.
    pub fn mark_saved(&mut self) {
        if let Some(editor) = self.active_editor() {
            self.saved_content_hash = Self::content_hash(&editor.content());
            // Note: we don't clear modified here — the caller should do that
        }
    }

    /// Check if the active editor's content matches the saved baseline.
    /// If so, clear the modified flag.
    pub fn check_modified(&mut self) {
        if let Some(editor) = self.active_editor() {
            let current = Self::content_hash(&editor.content());
            if current == self.saved_content_hash {
                // Content reverted to saved state — clear modified
                if let Some(e) = self.active_editor_mut() {
                    e.modified = false;
                }
            }
        }
    }

    /// Get the active VimEditor for the current sub-view (if any)
    pub fn active_editor(&self) -> Option<&VimEditor> {
        match &self.active_sub_view {
            Some(SubView::TableDDL) => self.ddl_editor.as_ref(),
            Some(SubView::PackageBody) | Some(SubView::TypeBody) => self.body_editor.as_ref(),
            Some(SubView::PackageDeclaration)
            | Some(SubView::TypeDeclaration)
            | Some(SubView::TriggerDeclaration) => self.decl_editor.as_ref(),
            None => self.editor.as_ref(), // Script/Function/Procedure
            _ => None,
        }
    }

    /// True when the grid is showing the table's rows rather than one of the
    /// other sub-views that borrow `query_result` (properties, attributes…).
    pub fn showing_table_data(&self) -> bool {
        matches!(self.active_sub_view, Some(SubView::TableData) | None)
    }

    /// Where a table tab's rows live right now: the grid's `query_result`
    /// while the Data sub-view is showing, the preserved copy otherwise.
    /// Loading through this keeps a load that is still streaming from
    /// appending its rows to whatever sub-view borrowed the grid.
    pub fn table_data_mut(&mut self) -> &mut Option<QueryResult> {
        if self.showing_table_data() {
            &mut self.query_result
        } else {
            &mut self.table_data_result
        }
    }

    /// Server diagnostics that apply to the editor currently shown.
    pub fn visible_server_diagnostics(&self) -> &[crate::ui::diagnostics::Diagnostic] {
        if self.server_diagnostics_view == self.active_sub_view {
            &self.server_diagnostics
        } else {
            &[]
        }
    }

    /// Get the active VimEditor mutably
    pub fn active_editor_mut(&mut self) -> Option<&mut VimEditor> {
        match &self.active_sub_view {
            Some(SubView::TableDDL) => self.ddl_editor.as_mut(),
            Some(SubView::PackageBody) | Some(SubView::TypeBody) => self.body_editor.as_mut(),
            Some(SubView::PackageDeclaration)
            | Some(SubView::TypeDeclaration)
            | Some(SubView::TriggerDeclaration) => self.decl_editor.as_mut(),
            None => self.editor.as_mut(), // Script/Function/Procedure
            _ => None,
        }
    }
}
