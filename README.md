# dbtui

A terminal-based database client with Vim-style navigation. Browse schemas, write SQL, execute queries, and explore data — all from the terminal.

Built with Rust, Ratatui, and Tokio. Vim editing powered by [vimltui](https://github.com/Di3go0-0/vimltui) ([crates.io](https://crates.io/crates/vimltui)).

## Features

- **Multi-database support** — Oracle, PostgreSQL, MySQL, SQL Server
- **Vim editing** — Powered by [vimltui](https://crates.io/crates/vimltui): full modal editing (Normal, Insert, Visual), operator+motion composition, f/F/t/T, dot repeat, search highlighting, registers, system clipboard
- **Schema explorer** — Browse connections, schemas, tables, views, packages, functions, and procedures; PostgreSQL and SQL Server list every database of the server under one connection
- **ER diagram** — The schema drawn in the terminal: tables with their columns and keys, foreign keys as lines, four zoom levels, a focus mode around one table, and Mermaid export (`D` or `<Space>vd`)
- **SQL editor** — Syntax highlighting, relative line numbers, search (`/`), and command mode (`:`)
- **Smart query execution** — Execute the query block at cursor (`<Space>Enter`) or visual selection
- **Result tabs** — Multiple result sets per script, switch with `{`/`}`
- **SQL completion (CMP)** — Context-aware autocompletion: tables after FROM, columns after SELECT/WHERE, Oracle schema hierarchy, alias resolution
- **SQL diagnostics (LCP)** — Real-time syntax, reference and lint checks underlined on the token at fault, with a gutter sign, a list panel (`<Space>x`) and `Ctrl+]` / `Ctrl+[` to jump between them
- **Server error marking** — When a statement or a compile fails, the line and column the database reported are marked in the editor; `K` shows the message
- **Bind variables** — `:variableName` prompts with persistent value memory across sessions
- **Error display** — Split pane showing error message and failed SQL side by side, with real line numbers
- **Data grid** — Cell-level navigation, visual selection (`v`), copy to clipboard (`y`)
- **Horizontal scroll** — Navigate wide tables with many columns
- **Per-tab connections** — Each tab tracks its own connection, auto-reconnect on script open
- **Theme system** — 6 built-in themes with transparent backgrounds
- **Leader key menu** — `<Space>` opens a command palette with all available actions
- **Encrypted export** — Connections, scripts and settings export to a single password-protected `.dbx` bundle (ChaCha20Poly1305 + Argon2)

## Installation

```bash
git clone https://github.com/Di3go0-0/dbtui.git
cd dbtui
cargo build --release
```

The binary will be at `target/release/dbtui`.

### Dependencies

- Rust 1.94 or newer (2024 edition)
- A C compiler — the Oracle driver builds a vendored copy of ODPI-C
- For clipboard support: `wl-copy` (Wayland), `xclip`, or `xsel`
- To *connect* to Oracle: the Oracle Instant Client libraries, which are loaded
  at runtime. They are not needed to build or run dbtui — only to open an
  Oracle connection. The other drivers work without them.

## Quick Start

```bash
# Run dbtui
./target/release/dbtui

# Or with a PostgreSQL connection via environment variable
DBTUI_POSTGRES_URL="postgres://user:pass@localhost/db" ./target/release/dbtui
```

Press `a` to add a new connection, or `?` for help.

## Keybindings

### Global

| Key | Action |
|-----|--------|
| `q` | Quit (warns if unsaved changes) |
| `:q!` | Force quit |
| `?` | Help |
| `a` | Add connection (from sidebar) |
| `F` | Filter databases, schemas or objects (what the cursor is on) |
| `[` / `]` | Previous/next tab |
| `Ctrl+h/j/k/l` | Navigate between panels |
| `Ctrl+arrows` | Navigate between panels |

### Leader Commands (`<Space>`)

| Sequence | Action |
|----------|--------|
| `<Space>Enter` | Execute query at cursor |
| `<Space>/` | Execute query in new result tab |
| `<Space>c` | Pick connection for script |
| `<Space>C` | Pick connection, database and schema for script |
| `<Space>t` | Pick theme |
| `<Space>bd` | Close tab |
| `<Space>vd` | ER diagram of the selected schema or table |
| `<Space>wd` | Close result tab |
| `<Space><Space>s` | Compile to database |

### SQL Completion (Insert mode)

| Key | Action |
|-----|--------|
| `Ctrl+Space` | Open/refresh completion popup |
| `Ctrl+N` / `Ctrl+P` | Next/previous suggestion |
| `Ctrl+Y` / `Enter` | Accept suggestion |
| `Esc` | Close popup |

### Editor (Vim)

| Key | Action |
|-----|--------|
| `i` / `a` / `o` / `O` | Enter Insert mode |
| `Esc` | Return to Normal mode |
| `v` / `V` / `Ctrl+v` | Visual mode (char/line/block) |
| `h/j/k/l` | Movement |
| `w` / `b` / `e` | Word motions |
| `gg` / `G` | Top/bottom of file |
| `d` / `y` / `c` | Delete/yank/change with motions |
| `p` / `P` | Paste from system clipboard |
| `/` / `?` | Search forward/backward |
| `n` / `N` | Next/previous match |
| `u` / `Ctrl+r` | Undo/redo |
| `:w` | Save |
| `:q` | Close buffer |
| `:wq` | Save and close |
| `:{number}` | Jump to line |
| `Ctrl+d` / `Ctrl+u` | Half-page scroll |

### Data Grid

| Key | Action |
|-----|--------|
| `h/j/k/l` | Navigate cells |
| `e` / `b` | Next/previous cell (wraps rows) |
| `v` | Toggle visual selection |
| `y` | Copy selection (or row) to clipboard |
| `{` / `}` | Switch result tabs |
| `g` / `G` | First/last row |
| `Esc` | Exit grid / exit visual mode |

### Table Relations

A table tab has a **Relations** sub-view (cycle with `[` / `]`): the ER
diagram of the table with the tables it references and the ones that
reference it, with the same keys as the diagram tab. `<Space>vd` opens the
whole schema's diagram centred on the table.

### ER Diagram

`D` or `<Space>vd` on a schema, a category or a table in the explorer opens
the schema's entity-relationship diagram as a tab, with every table of the
schema, related or not. Tables are boxes with their columns (`●` primary
key, `○` foreign key), foreign keys are lines ending in an arrow at the
referenced table. Four zoom levels (`zi` / `zo`) show every column, only
the keys, just the names, or one-row chips; big schemas open zoomed out.
`<Space>Enter` focuses one table with its neighbours, `f` goes back to the
whole schema.

| Key | Action |
|-----|--------|
| `h/j/k/l` or arrows | Select the nearest table in that direction (the view follows) |
| `H/J/K/L` | Pan the view |
| `Ctrl+d` / `Ctrl+u` | Half page down / up |
| `w` / `b` | Select next / previous table |
| `g` / `G` | Select first / last table |
| `Enter` | Step into the selected table's columns: `j`/`k` walk them, `Enter` on a foreign key jumps to the referenced table, `Esc` steps out |
| `<Space>Enter` | Focus the selected table (its neighbours around it) |
| `f` | Toggle focused neighbourhood / whole schema |
| `>` / `<` | In focus mode, one more / one fewer hop of neighbours (depth 1 = direct relations, 2 = their relations too) |
| `zi` / `zo` | Zoom in / out: full columns, keys only, names, mini chips |
| `/` then `n` / `N` | Find a table by name, next / previous match |
| `\` then `n` / `N` | Find a column by name across the tables; lands on the table and the column |
| `zz` | Centre on the selected table |
| `o` | Open the selected table |
| `m` | Export as Mermaid `erDiagram` |
| `r` | Reload |

### Diagnostics

| Key | Action |
|-----|--------|
| `Ctrl+]` / `Ctrl+[` | Jump to next/previous diagnostic |
| `K` | Show the diagnostic on the current line |
| `<Space>x` | Toggle the diagnostics list |

### Connection Dialog

| Key | Action |
|-----|--------|
| `Tab` / `Shift+Tab` | Next/previous field |
| `Ctrl+t` | Cycle database type |
| `Ctrl+g` | Cycle group |
| `Ctrl+p` | Show/hide the password |
| `Ctrl+u` | Clear the current field |
| `Ctrl+s` | Save without connecting |
| `Enter` | Connect |

Fields accept pasted text. A value longer than the field scrolls to keep the
cursor in view, and the password row shows its character count once it no
longer fits, so a long pasted secret can be checked without revealing it.

### Scripts Panel

| Key | Action |
|-----|--------|
| `Enter` | Open script |
| `n` | New script |
| `d` | Delete script |
| `D` | Duplicate script |
| `r` | Rename script |

## Supported Databases

| Database | Schemas | Tables | Views | Packages | Functions | Procedures | Query Execution |
|----------|---------|--------|-------|----------|-----------|------------|-----------------|
| Oracle | Yes | Yes | Yes | Yes | Yes | Yes | Yes |
| PostgreSQL | Yes | Yes | Yes | No | Yes | Yes | Yes |
| MySQL | Yes | Yes | Yes | No | Yes | Yes | Yes |
| SQL Server | Yes | Yes | Yes | No | Yes | Yes | Yes |

PostgreSQL and SQL Server have a catalog level above schemas, so their tree is
`Connection → Databases → Schema → Category`: every database the login can open
is listed, the one the connection points at expands by itself, and the others
get their own connection pool the first time they are expanded. Schemas are
named `database.schema` wherever a schema is picked.

Each script is aimed somewhere of its own. `<Space>c` picks its connection;
`<Space>C` opens the connections, databases and schemas side by side (as many
columns as the engine has), and `Enter` aims the script at what is highlighted.
How far to the right decides how much of a name completion writes, and where
the script runs:

| Aimed at | SQL Server | PostgreSQL | MySQL | Oracle |
|----------|------------|------------|-------|--------|
| Connection | `database.schema.table` | `schema.table` | `database.table` | `schema.table` |
| Database | `schema.table` | `schema.table` | `table` | — |
| Schema | `table` | `table` | — | `table` |

The top bar shows the level and the status bar the place
(`database.schema@connection`). It is remembered with the script and never
affects another one. On SQL Server and MySQL a script that runs `USE other`
moves with it, and on SQL Server `GO` lines split it into batches.

A SQL Server session has no schema to set, so in a script aimed at a schema the
unqualified names of its objects are sent with it; the text of a procedure,
function, view or trigger is stored as written.

## Themes

Switch themes with `<Space>t`:

- **Tokyo Night** — Blue and purple tones
- **Catppuccin** — Pastel lavender palette
- **Dracula** — Purple and pink accents
- **Nord** — Arctic blue tones
- **Gruvbox** — Warm brown and orange
- **Default** — Classic blue

All themes use transparent backgrounds — your terminal's background shows through.

## Architecture

```
src/
  core/       — Database adapter trait, models, errors, storage, encryption
  drivers/    — Per-database implementations (Oracle, PostgreSQL, MySQL, SQL Server)
  ui/         — Terminal UI (Ratatui rendering, input handling, widgets)
    completion.rs — Context-aware SQL autocompletion engine
    diagnostics.rs — SQL validation against database metadata
    sql_tokens.rs  — Shared SQL tokenizer for completion and diagnostics
    widgets/  — Sidebar, data grid, status bar, dialogs
    tabs/     — Tab management and workspace state
  main.rs     — Tokio runtime, terminal setup, event loop
```

**Hard constraints:**
- No database logic in `src/ui/`
- No UI logic in `src/drivers/` or `src/core/`
- No blocking in UI thread (all DB operations async via Tokio + mpsc channels)
- No `.unwrap()` or `.expect()` in production code

## Data Storage

Configuration and scripts are stored in the XDG data directory:

```
~/.local/share/dbtui/
  connections.json   — Connection configs, passwords included (owner-only, mode 0600)
  scripts/           — SQL script files
  object_filters.json — Saved schema/object filters
  script_connections.json — Script-to-connection mappings
  script_targets.json — Database and schema each script is aimed at
  bind_variables.json    — Persisted bind variable values
  theme.txt          — Selected theme
```

`connections.json` is plain JSON: it is protected by file permissions, not by
encryption. Use the encrypted export (`.dbx`) to move connections between
machines.

## License

MIT License. See [LICENSE](LICENSE) for details.
