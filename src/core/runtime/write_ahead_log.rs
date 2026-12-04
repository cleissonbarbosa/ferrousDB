use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{self, BufWriter, Write},
    path::Path,
};

use crate::core::{
    alter::Alteration,
    index::Index,
    log_rotation::{rotate_if_full, MAX_LOG_BYTES},
    names::sql_name,
    permissions::keep_as_private,
    view::View,
};
use crate::core::{
    parser::command::{Assignment, Inserted, SQLCommand},
    query::Select,
    table::Table,
};

pub struct WriteAheadLog {
    writer: BufWriter<File>,
}

#[derive(Debug, Serialize, Deserialize)]
pub enum LogEntry {
    Command(String),
    SelectFrom(Select),
    DeleteFrom {
        table: String,
        condition: Option<String>,
    },
    Update {
        table: String,
        /// Those that are `DEFAULT` are that word.
        assignments: HashMap<String, Assignment>,
        condition: Option<String>,
    },
}

impl WriteAheadLog {
    /// Opens the log at `log_path` of the database at `database`.
    pub fn new(log_path: &Path, database: &Path) -> io::Result<Self> {
        // A full log that cannot be put aside is still written: that loses
        // nothing, unlike refusing the statement.
        let _ = rotate_if_full(log_path, MAX_LOG_BYTES);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)?;
        keep_as_private(database, &file);

        Ok(WriteAheadLog {
            writer: BufWriter::new(file),
        })
    }

    /// Appends one already parsed statement to the log.
    pub fn log(&mut self, command: &SQLCommand) -> io::Result<()> {
        let entry = match command {
            SQLCommand::CreateTable {
                name,
                columns,
                constraints,
                ..
            } => {
                let mut table = Table::new(name.clone(), columns.clone());
                table.constraints.clone_from(constraints);
                LogEntry::Command(table.to_sql())
            }
            SQLCommand::CreateTableAs {
                name, query_sql, ..
            } => LogEntry::Command(format!("CREATE TABLE {} AS {}", name, query_sql)),
            SQLCommand::UpdateFrom {
                table, from_sql, ..
            } => LogEntry::Command(format!("UPDATE {} FROM {}", table, from_sql)),
            SQLCommand::DropTable { name, .. } => LogEntry::Command(format!("DROP TABLE {}", name)),
            SQLCommand::CreateIndex {
                name,
                table,
                keys,
                condition,
                index_type,
                ..
            } => {
                let index = Index::on(table.clone(), keys.clone(), condition.clone(), *index_type);
                LogEntry::Command(index.to_sql(name.as_deref().unwrap_or_default()))
            }
            SQLCommand::CreateTrigger { trigger, .. } => LogEntry::Command(trigger.to_sql()),
            SQLCommand::DropTrigger { name, .. } => {
                LogEntry::Command(format!("DROP TRIGGER {}", name))
            }
            SQLCommand::AlterTable { table, changes } => {
                let changes: Vec<String> = changes.iter().map(Alteration::to_string).collect();
                LogEntry::Command(format!("ALTER TABLE {} {}", table, changes.join(", ")))
            }
            SQLCommand::DropIndex { name, .. } => LogEntry::Command(format!("DROP INDEX {}", name)),
            SQLCommand::CreateView {
                name,
                columns,
                query,
                ..
            } => {
                let view = View {
                    name: name.clone(),
                    columns: columns.clone(),
                    query: query.to_string(),
                };
                LogEntry::Command(view.to_sql())
            }
            SQLCommand::DropView { name, .. } => LogEntry::Command(format!("DROP VIEW {}", name)),
            SQLCommand::InsertInto {
                table,
                columns,
                rows,
            } => LogEntry::Command(insert_text(table, columns.as_deref(), rows)),
            SQLCommand::InsertSelect {
                table,
                columns,
                query,
            } => {
                let table = sql_name(table);
                let columns = columns.as_ref().map_or_else(String::new, |columns| {
                    let names: Vec<_> = columns.iter().map(|column| sql_name(column)).collect();
                    format!(" ({})", names.join(", "))
                });
                LogEntry::Command(format!("INSERT INTO {table}{columns} {query}"))
            }
            SQLCommand::SelectFrom(select) => LogEntry::SelectFrom(select.clone()),
            SQLCommand::ExtendedQuery(sql) => LogEntry::Command(sql.clone()),
            SQLCommand::ExplainQueryPlan(select) => {
                LogEntry::Command(format!("EXPLAIN QUERY PLAN {select}"))
            }
            SQLCommand::DeleteFrom { table, condition } => LogEntry::DeleteFrom {
                table: table.clone(),
                condition: condition.clone(),
            },
            SQLCommand::Update {
                table,
                assignments,
                condition,
            } => LogEntry::Update {
                table: table.clone(),
                assignments: (assignments.iter())
                    .map(|(column, assignment)| (column.clone(), logged(assignment)))
                    .collect(),
                condition: condition.clone(),
            },
            SQLCommand::PragmaForeignKeys { .. } => {
                LogEntry::Command("PRAGMA foreign_keys".to_string())
            }
            SQLCommand::Begin => LogEntry::Command("BEGIN".to_string()),
            SQLCommand::BeginConcurrent => LogEntry::Command("BEGIN CONCURRENT".to_string()),
            SQLCommand::Commit => LogEntry::Command("COMMIT".to_string()),
            SQLCommand::Rollback => LogEntry::Command("ROLLBACK".to_string()),
            SQLCommand::Savepoint { name } => {
                LogEntry::Command(format!("SAVEPOINT {}", sql_name(name)))
            }
            SQLCommand::RollbackTo { name } => {
                LogEntry::Command(format!("ROLLBACK TO SAVEPOINT {}", sql_name(name)))
            }
            SQLCommand::Release { name } => {
                LogEntry::Command(format!("RELEASE SAVEPOINT {}", sql_name(name)))
            }
            SQLCommand::Analyze { table } => match table {
                Some(name) => LogEntry::Command(format!("ANALYZE {}", sql_name(name))),
                None => LogEntry::Command("ANALYZE".to_string()),
            },
            SQLCommand::CreateFullTextIndex {
                name,
                table,
                column,
                if_not_exists,
            } => {
                let ine = if *if_not_exists { "IF NOT EXISTS " } else { "" };
                LogEntry::Command(format!(
                    "CREATE FULLTEXT INDEX {ine}{} ON {} ({})",
                    sql_name(name),
                    sql_name(table),
                    sql_name(column)
                ))
            }
            SQLCommand::CreateVectorIndex {
                name,
                table,
                column,
                metric,
                if_not_exists,
            } => {
                let ine = if *if_not_exists { "IF NOT EXISTS " } else { "" };
                LogEntry::Command(format!(
                    "CREATE VECTOR INDEX {ine}{} ON {} ({}) USING {metric}",
                    sql_name(name),
                    sql_name(table),
                    sql_name(column)
                ))
            }
            SQLCommand::Vacuum => LogEntry::Command("VACUUM".to_string()),
            SQLCommand::Pragma { name, arg } => LogEntry::Command(match arg {
                Some(v) => format!("PRAGMA {name} = {v}"),
                None => format!("PRAGMA {name}"),
            }),
            SQLCommand::CreateUniqueIndex {
                name,
                table,
                keys,
                condition,
                index_type,
                ..
            } => {
                let mut text = String::from("CREATE UNIQUE INDEX ");
                if let Some(name) = name {
                    text.push_str(name);
                    text.push(' ');
                }
                let index = Index::on(table.clone(), keys.clone(), condition.clone(), *index_type);
                text.push_str(&format!("ON {table} {}", index.on_sql()));
                LogEntry::Command(text)
            }
            SQLCommand::InsertUpsert { table, .. } => {
                LogEntry::Command(format!("INSERT (UPSERT/RETURNING) INTO {table}"))
            }
            SQLCommand::UpdateReturning { table, .. } => {
                LogEntry::Command(format!("UPDATE {table} RETURNING"))
            }
            SQLCommand::DeleteReturning { table, .. } => {
                LogEntry::Command(format!("DELETE FROM {table} RETURNING"))
            }
        };

        let entry_str = serde_json::to_string(&entry)?;
        writeln!(self.writer, "{}", entry_str)?;
        self.writer.flush()?;
        Ok(())
    }
}

fn logged(assignment: &Assignment) -> Assignment {
    match assignment {
        Assignment::Default => Assignment::Expr("DEFAULT".to_string()),
        assignment => assignment.clone(),
    }
}

/// The text of an INSERT.
fn insert_text(table: &str, columns: Option<&[String]>, rows: &[Vec<Inserted>]) -> String {
    if columns.is_some_and(<[String]>::is_empty) {
        return format!("INSERT INTO {table} DEFAULT VALUES");
    }
    let columns = match columns {
        Some(columns) => format!(" ({})", columns.join(", ")),
        None => String::new(),
    };
    let rows: Vec<String> = rows
        .iter()
        .map(|row| {
            let values: Vec<String> = row.iter().map(value_text).collect();
            format!("({})", values.join(", "))
        })
        .collect();
    format!(
        "INSERT INTO {}{} VALUES {}",
        table,
        columns,
        rows.join(", ")
    )
}

fn value_text(value: &Inserted) -> String {
    match value {
        Inserted::Value(Some(value)) => value.to_sql(),
        Inserted::Value(None) => "NULL".to_string(),
        Inserted::Expr(text) => text.clone(),
        Inserted::Default => "DEFAULT".to_string(),
    }
}
