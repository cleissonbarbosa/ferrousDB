use crate::core::alter::Alteration;
use crate::core::index::IndexType;
use crate::core::query::Select;
use crate::{core::table::ColumnSchema, DataType};
use std::collections::HashMap;

#[derive(Debug, PartialEq)]
pub enum SQLCommand {
    CreateTable {
        name: String,
        columns: Vec<ColumnSchema>,
        if_not_exists: bool,
    },
    DropTable {
        name: String,
        if_exists: bool,
    },
    AlterTable {
        table: String,
        /// Made one after the other.
        changes: Vec<Alteration>,
    },
    CreateIndex {
        /// `None` to have a name picked.
        name: Option<String>,
        table: String,
        column: String,
        index_type: IndexType,
        if_not_exists: bool,
    },
    DropIndex {
        name: String,
        if_exists: bool,
    },
    CreateView {
        name: String,
        /// The names of its columns, or none for those of the query.
        columns: Vec<String>,
        query: Select,
        if_not_exists: bool,
    },
    DropView {
        name: String,
        if_exists: bool,
    },
    InsertInto {
        table: String,
        /// The columns the values are for, or `None` for all the columns of
        /// the table in their order.
        columns: Option<Vec<String>>,
        /// The values of each row, where `None` is NULL.
        rows: Vec<Vec<Option<DataType>>>,
    },
    SelectFrom(Select),
    DeleteFrom {
        table: String,
        condition: Option<String>,
    },
    Update {
        table: String,
        /// The new value of each column, where `None` is NULL.
        assignments: HashMap<String, Option<DataType>>,
        condition: Option<String>,
    },
    Begin,
    Commit,
    Rollback,
}
