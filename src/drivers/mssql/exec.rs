//! Execution of user statements on SQL Server.

use std::collections::HashSet;
use std::sync::Arc;

use futures_util::TryStreamExt;
use tiberius::{QueryItem, QueryStream};

use crate::core::adapter::leading_keyword;
use crate::core::error::{DbError, DbResult, ErrorPosition};
use crate::core::models::DatabaseType;
use crate::drivers::mssql::error::statement_error;
use crate::drivers::mssql::pool::{MssqlClient, MssqlPool};
use crate::drivers::mssql::qualify::{SchemaNames, qualify_batch};
use crate::drivers::mssql::value::mssql_row_to_strings;
use crate::drivers::sink::{RowSink, RowWriter, success_message};
use crate::drivers::statement::{Batch, contains_keyword, is_row_producing, split_go_batches};

/// How a statement ended.
enum Completion {
    /// It returned a result set (possibly empty); the rows are in the writer.
    Rows,
    /// It returned no result set. The count is unknown for a raw batch.
    Affected(Option<u64>),
    /// The receiver hung up before the last row was read.
    ReceiverGone,
}

/// Run one user script and deliver its outcome to `sink`.
///
/// The pool's other users must find the session as they left it, so whatever
/// the script did to it is undone: a `USE` is reverted, and a transaction
/// left open is rolled back and reported.
///
/// With a `schema`, unqualified names resolve in it first.
pub(super) async fn run(
    pool: &Arc<MssqlPool>,
    sql: &str,
    schema: Option<&str>,
    sink: RowSink<'_>,
) -> DbResult<()> {
    let mut writer = RowWriter::new(sink);
    let mut batches = split_go_batches(sql);
    let mut pooled = pool.get().await?;
    // Until the session is known to be clean, dropping it closes it: the tab
    // may be closed or the query cancelled at any point.
    pooled.set_reusable(false);

    let client = pooled.client()?;
    if let Some(schema) = schema
        && let Some(mut names) = schema_names(client, schema).await?
    {
        for batch in &mut batches {
            // After a `USE` the names are another database's.
            if contains_keyword(DatabaseType::SqlServer, &batch.sql, &["USE"]) {
                break;
            }
            batch.sql = qualify_batch(&batch.sql, &mut names);
        }
    }
    let completion = match run_batches(client, &batches, &mut writer).await? {
        Completion::ReceiverGone => return Ok(()),
        completion => completion,
    };

    let state = session_state(client).await?;
    if state.open_transactions > 0 {
        return Err(DbError::QueryFailed(
            "the script left a transaction open, so it was rolled back; \
             run BEGIN TRAN and its COMMIT in the same execution"
                .to_string(),
        ));
    }
    // `SET` options of a script sent in several batches outlive them.
    let keeps_options =
        batches.len() > 1 && contains_keyword(DatabaseType::SqlServer, sql, &["SET"]);
    if state.database == pool.database && !keeps_options {
        pooled.set_reusable(true);
    }

    if let Completion::Affected(count) = completion {
        writer.set_message(success_message(count));
    }
    writer.finish().await;
    Ok(())
}

/// The objects of `schema`, and those an unqualified name reaches anyway.
/// `None` when the schema is the login's default, where there is nothing to
/// qualify.
async fn schema_names(client: &mut MssqlClient, schema: &str) -> DbResult<Option<SchemaNames>> {
    const SQL: &str = "SELECT LOWER(o.name), \
            CAST(CASE WHEN s.name = @P1 THEN 1 ELSE 0 END AS int), \
            CAST(CASE WHEN SCHEMA_NAME() = @P1 THEN 1 ELSE 0 END AS int) \
         FROM sys.schemas s LEFT JOIN sys.objects o ON o.schema_id = s.schema_id \
           AND o.type IN ('U','V','P','PC','X','FN','IF','TF','AF','FS','FT','SN','SO','TR') \
         WHERE s.name IN (@P1, SCHEMA_NAME(), N'dbo')";
    let rows = client
        .query(SQL, &[&schema])
        .await
        .map_err(|e| statement_error(&e))?
        .into_first_result()
        .await
        .map_err(|e| statement_error(&e))?;
    let mut names = SchemaNames {
        schema: schema.to_string(),
        inside: HashSet::new(),
        reachable: HashSet::new(),
    };
    for row in &rows {
        if row.get::<i32, _>(2) == Some(1) {
            return Ok(None);
        }
        if let Some(name) = row.get::<&str, _>(0) {
            if row.get::<i32, _>(1) == Some(1) {
                names.inside.insert(name.to_string());
            } else {
                names.reachable.insert(name.to_string());
            }
        }
    }
    Ok(Some(names))
}

/// What a script may have changed in its session.
struct SessionState {
    database: String,
    open_transactions: i32,
}

async fn session_state(client: &mut MssqlClient) -> DbResult<SessionState> {
    let row = client
        .simple_query("SELECT DB_NAME(), @@TRANCOUNT")
        .await
        .map_err(|e| statement_error(&e))?
        .into_row()
        .await
        .map_err(|e| statement_error(&e))?;
    Ok(SessionState {
        database: row
            .as_ref()
            .and_then(|r| r.get::<&str, _>(0))
            .unwrap_or_default()
            .to_string(),
        open_transactions: row
            .as_ref()
            .and_then(|r| r.get::<i32, _>(1))
            .unwrap_or_default(),
    })
}

/// Run the batches of a script in order on one session. The rows shown are
/// those of the first batch that returns any.
async fn run_batches(
    client: &mut MssqlClient,
    batches: &[Batch],
    writer: &mut RowWriter<'_>,
) -> DbResult<Completion> {
    let single = batches.len() == 1 && batches.iter().all(|b| b.repeat == 1);
    let mut shown = false;
    let mut affected: Option<u64> = None;
    for batch in batches {
        for _ in 0..batch.repeat {
            let completion = run_one(client, &batch.sql, single, !shown, writer)
                .await
                .map_err(|e| shift_position(e, batch.first_line))?;
            match completion {
                Completion::ReceiverGone => return Ok(Completion::ReceiverGone),
                Completion::Rows => shown = true,
                Completion::Affected(Some(n)) => affected = Some(affected.unwrap_or(0) + n),
                Completion::Affected(None) => {}
            }
        }
    }
    Ok(if shown {
        Completion::Rows
    } else {
        Completion::Affected(affected)
    })
}

/// Run one batch. `single` says it is the whole script.
async fn run_one(
    client: &mut MssqlClient,
    sql: &str,
    single: bool,
    show: bool,
    writer: &mut RowWriter<'_>,
) -> DbResult<Completion> {
    // `USE` and `SET` only change the session when sent as a raw batch. With
    // later batches to come they have to; on their own they are scoped to the
    // batch, so the session goes back to the pool unchanged.
    let changes_session = matches!(leading_keyword(sql).as_str(), "USE" | "SET");
    let returns_rows = is_row_producing(DatabaseType::SqlServer, sql);
    if changes_session && single && returns_rows {
        return run_scoped(client, sql, show, writer).await;
    }
    // Only DML has a count worth the detour through `sp_executesql`, and it
    // refuses statements that must open their batch (`CREATE PROCEDURE`).
    let counted = matches!(
        leading_keyword(sql).as_str(),
        "INSERT" | "UPDATE" | "DELETE" | "MERGE"
    ) || (changes_session && single);
    if returns_rows || !counted {
        return run_batch(client, sql, show, writer).await;
    }
    run_counted(client, sql).await
}

/// Move an error reported against one batch to its line in the script.
fn shift_position(error: DbError, first_line: usize) -> DbError {
    match error {
        DbError::QueryFailedAt { message, position } => DbError::QueryFailedAt {
            message,
            position: ErrorPosition {
                line: position.line + first_line,
                ..position
            },
        },
        other => other,
    }
}

/// Run a statement that returns no rows through `sp_executesql`, which
/// reports how many rows it touched.
async fn run_counted(client: &mut MssqlClient, sql: &str) -> DbResult<Completion> {
    let outcome = client
        .execute(sql, &[])
        .await
        .map_err(|e| statement_error(&e))?;
    Ok(Completion::Affected(Some(outcome.total())))
}

/// Run a batch through `sp_executesql`, where the database and the options it
/// sets last only as long as it does.
async fn run_scoped(
    client: &mut MssqlClient,
    sql: &str,
    show: bool,
    writer: &mut RowWriter<'_>,
) -> DbResult<Completion> {
    let stream = client
        .query(sql, &[])
        .await
        .map_err(|e| statement_error(&e))?;
    read_rows(stream, show, writer).await
}

/// Run a raw batch and feed the rows of its first result set to `writer`.
///
/// A raw batch, not `sp_executesql`, so user SQL behaves the way it does in
/// SSMS — `DECLARE`, temp tables and multiple statements all share one batch
/// scope.
///
/// Later result sets are read to the end but not shown: their rows do not fit
/// the first set's header. Reading them lets the whole batch run, surfaces an
/// error raised by a later statement, and leaves the connection reusable.
async fn run_batch(
    client: &mut MssqlClient,
    sql: &str,
    show: bool,
    writer: &mut RowWriter<'_>,
) -> DbResult<Completion> {
    let stream = client
        .simple_query(sql)
        .await
        .map_err(|e| statement_error(&e))?;
    read_rows(stream, show, writer).await
}

/// Read `stream` to its end, feeding its first result set to `writer` when
/// `show` is set.
async fn read_rows(
    mut stream: QueryStream<'_>,
    show: bool,
    writer: &mut RowWriter<'_>,
) -> DbResult<Completion> {
    let mut has_result_set = false;
    while let Some(item) = stream.try_next().await.map_err(|e| statement_error(&e))? {
        match item {
            // Taken from the metadata rather than the first row, so an empty
            // result set still renders its headers.
            QueryItem::Metadata(meta) if show && meta.result_index() == 0 => {
                has_result_set = true;
                writer.set_columns(
                    meta.columns()
                        .iter()
                        .map(|c| c.name().to_string())
                        .collect(),
                );
            }
            QueryItem::Row(row) if show && row.result_index() == 0 => {
                if !writer.push(mssql_row_to_strings(&row)).await {
                    return Ok(Completion::ReceiverGone);
                }
            }
            QueryItem::Metadata(_) | QueryItem::Row(_) => {}
        }
    }

    Ok(if has_result_set {
        Completion::Rows
    } else {
        // `EXEC` of a procedure that selects nothing, or a procedural batch
        // made only of DML.
        Completion::Affected(None)
    })
}
