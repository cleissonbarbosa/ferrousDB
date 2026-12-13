//! Zero-dependency pure-Rust SQLite 3 file importer.
//!
//! Reads the SQLite 3 B-tree format directly (header, `sqlite_schema` on
//! page 1, interior/leaf table B-trees, overflow chains, and record serial
//! types) and imports tables, rows, indexes, views, and triggers into a
//! FerrousDB [`Connection`] with a structured migration report.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::Path,
};

use serde::{Deserialize, Serialize};

use crate::{
    core::{
        engine::database::Connection,
        expr::{names::sql_name, params::Param},
        runtime::error_handling::FerrousDBError,
        schema::{row::DataType, table::Constraint},
    },
    TableSchema,
};

const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const BATCH_ROWS: usize = 32;
const BATCH_BYTES: usize = 1024 * 1024;

/// Structured migration report produced by [`Connection::import_sqlite_file`]
/// and [`Connection::import_sqlite_bytes`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqliteImportReport {
    pub tables_created: usize,
    pub tables_skipped: usize,
    pub rows_copied: u64,
    pub rows_failed: u64,
    pub indexes_created: usize,
    pub views_created: usize,
    pub triggers_created: usize,
    pub warnings: Vec<String>,
}

impl SqliteImportReport {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

#[derive(Debug, Clone)]
enum SqliteValue {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

#[derive(Debug, Clone)]
struct SchemaItem {
    kind: String,
    name: String,
    #[allow(dead_code)]
    tbl_name: String,
    rootpage: u32,
    sql: String,
}

struct SqliteFile<'a> {
    data: &'a [u8],
    page_size: usize,
    usable_size: usize,
    encoding: u32,
}

impl<'a> SqliteFile<'a> {
    fn parse(data: &'a [u8]) -> Result<Self, FerrousDBError> {
        if data.len() < 100 || &data[0..16] != SQLITE_MAGIC {
            return Err(FerrousDBError::ParseError(
                "Input is not a valid SQLite 3 database file (missing 'SQLite format 3' header)"
                    .to_string(),
            ));
        }
        let raw_ps = u16::from_be_bytes([data[16], data[17]]);
        let page_size = if raw_ps == 1 { 65536 } else { raw_ps as usize };
        if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() {
            return Err(FerrousDBError::ParseError(format!(
                "Invalid SQLite page size: {page_size}"
            )));
        }
        let reserved = data[20] as usize;
        let usable_size = page_size.saturating_sub(reserved);
        if usable_size < 480 {
            return Err(FerrousDBError::ParseError(format!(
                "Invalid SQLite usable page size: {usable_size}"
            )));
        }
        let encoding = u32::from_be_bytes([data[56], data[57], data[58], data[59]]);
        Ok(Self {
            data,
            page_size,
            usable_size,
            encoding,
        })
    }

    fn page(&self, page_no: u32) -> Result<&'a [u8], FerrousDBError> {
        if page_no == 0 {
            return Err(FerrousDBError::ParseError(
                "Invalid SQLite page number 0".to_string(),
            ));
        }
        let start = (page_no as usize - 1)
            .checked_mul(self.page_size)
            .ok_or_else(|| FerrousDBError::ParseError("SQLite page offset overflow".to_string()))?;
        let end = start + self.page_size;
        if end > self.data.len() {
            return Err(FerrousDBError::ParseError(format!(
                "SQLite page {page_no} extends past end of file ({} bytes)",
                self.data.len()
            )));
        }
        Ok(&self.data[start..end])
    }

    fn scan_table(&self, root_page: u32) -> Result<Vec<(i64, Vec<SqliteValue>)>, FerrousDBError> {
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        self.walk_table_btree(root_page, &mut visited, &mut out)?;
        Ok(out)
    }

    fn walk_table_btree(
        &self,
        page_no: u32,
        visited: &mut HashSet<u32>,
        out: &mut Vec<(i64, Vec<SqliteValue>)>,
    ) -> Result<(), FerrousDBError> {
        if !visited.insert(page_no) {
            return Err(FerrousDBError::ParseError(format!(
                "Cycle detected in SQLite B-tree at page {page_no}"
            )));
        }
        let page = self.page(page_no)?;
        let hdr_off = if page_no == 1 { 100 } else { 0 };
        if hdr_off + 8 > page.len() {
            return Err(FerrousDBError::ParseError(format!(
                "Truncated SQLite B-tree header on page {page_no}"
            )));
        }
        let page_type = page[hdr_off];
        let cell_count = u16::from_be_bytes([page[hdr_off + 3], page[hdr_off + 4]]) as usize;

        match page_type {
            0x0d => {
                // Table B-tree leaf page.
                let ptr_start = hdr_off + 8;
                for i in 0..cell_count {
                    let po = ptr_start + i * 2;
                    if po + 2 > page.len() {
                        break;
                    }
                    let cell_off = u16::from_be_bytes([page[po], page[po + 1]]) as usize;
                    if cell_off >= self.usable_size {
                        continue;
                    }
                    let (payload_len, n1) = read_varint(&page[cell_off..])?;
                    let (rowid, n2) = read_varint(&page[cell_off + n1..])?;
                    let payload_start = cell_off + n1 + n2;
                    let payload =
                        self.read_cell_payload(page, payload_start, payload_len as usize)?;
                    let values = self.decode_record(&payload)?;
                    out.push((rowid as i64, values));
                }
            }
            0x05 => {
                // Table B-tree interior page.
                if hdr_off + 12 > page.len() {
                    return Err(FerrousDBError::ParseError(format!(
                        "Truncated interior page header on page {page_no}"
                    )));
                }
                let right_most = u32::from_be_bytes([
                    page[hdr_off + 8],
                    page[hdr_off + 9],
                    page[hdr_off + 10],
                    page[hdr_off + 11],
                ]);
                let ptr_start = hdr_off + 12;
                for i in 0..cell_count {
                    let po = ptr_start + i * 2;
                    if po + 2 > page.len() {
                        break;
                    }
                    let cell_off = u16::from_be_bytes([page[po], page[po + 1]]) as usize;
                    if cell_off + 4 > page.len() {
                        continue;
                    }
                    let left_child = u32::from_be_bytes([
                        page[cell_off],
                        page[cell_off + 1],
                        page[cell_off + 2],
                        page[cell_off + 3],
                    ]);
                    self.walk_table_btree(left_child, visited, out)?;
                }
                self.walk_table_btree(right_most, visited, out)?;
            }
            other => {
                return Err(FerrousDBError::ParseError(format!(
                    "Unsupported SQLite B-tree page type 0x{other:02x} on page {page_no}"
                )));
            }
        }
        Ok(())
    }

    fn read_cell_payload(
        &self,
        page: &[u8],
        start: usize,
        payload_len: usize,
    ) -> Result<Vec<u8>, FerrousDBError> {
        let u = self.usable_size;
        let x = u.saturating_sub(35);
        if payload_len <= x {
            let end = start.checked_add(payload_len).ok_or_else(|| {
                FerrousDBError::ParseError("SQLite payload length overflow".to_string())
            })?;
            if end > page.len() {
                return Err(FerrousDBError::ParseError(
                    "SQLite inline payload extends past page boundary".to_string(),
                ));
            }
            return Ok(page[start..end].to_vec());
        }

        let m = ((u - 12) * 32 / 255).saturating_sub(23);
        let k = m + ((payload_len - m) % (u - 4));
        let inline_len = if k <= x { k } else { m };
        if start + inline_len + 4 > page.len() {
            return Err(FerrousDBError::ParseError(
                "SQLite overflow cell extends past page boundary".to_string(),
            ));
        }

        let mut buf = Vec::with_capacity(payload_len);
        buf.extend_from_slice(&page[start..start + inline_len]);
        let mut next_page = u32::from_be_bytes([
            page[start + inline_len],
            page[start + inline_len + 1],
            page[start + inline_len + 2],
            page[start + inline_len + 3],
        ]);
        let mut seen = HashSet::new();
        while buf.len() < payload_len && next_page != 0 {
            if !seen.insert(next_page) {
                return Err(FerrousDBError::ParseError(
                    "Cycle detected in SQLite overflow chain".to_string(),
                ));
            }
            let ov = self.page(next_page)?;
            let next = u32::from_be_bytes([ov[0], ov[1], ov[2], ov[3]]);
            let remaining = payload_len - buf.len();
            let take = remaining.min(u - 4);
            buf.extend_from_slice(&ov[4..4 + take]);
            next_page = next;
        }
        Ok(buf)
    }

    fn decode_record(&self, payload: &[u8]) -> Result<Vec<SqliteValue>, FerrousDBError> {
        if payload.is_empty() {
            return Ok(Vec::new());
        }
        let (header_len, mut h_pos) = read_varint(payload)?;
        let header_end = (header_len as usize).min(payload.len());
        let mut serial_types = Vec::new();
        while h_pos < header_end {
            let (st, n) = read_varint(&payload[h_pos..header_end])?;
            serial_types.push(st);
            h_pos += n;
        }

        let mut b_pos = header_end;
        let mut values = Vec::with_capacity(serial_types.len());
        for st in serial_types {
            let val = match st {
                0 => SqliteValue::Null,
                1 => {
                    let b = take_bytes(payload, &mut b_pos, 1)?;
                    SqliteValue::Int(b[0] as i8 as i64)
                }
                2 => {
                    let b = take_bytes(payload, &mut b_pos, 2)?;
                    SqliteValue::Int(i16::from_be_bytes([b[0], b[1]]) as i64)
                }
                3 => {
                    let b = take_bytes(payload, &mut b_pos, 3)?;
                    let sign = if b[0] & 0x80 != 0 { 0xff } else { 0x00 };
                    SqliteValue::Int(i32::from_be_bytes([sign, b[0], b[1], b[2]]) as i64)
                }
                4 => {
                    let b = take_bytes(payload, &mut b_pos, 4)?;
                    SqliteValue::Int(i32::from_be_bytes([b[0], b[1], b[2], b[3]]) as i64)
                }
                5 => {
                    let b = take_bytes(payload, &mut b_pos, 6)?;
                    let sign = if b[0] & 0x80 != 0 { 0xff } else { 0x00 };
                    SqliteValue::Int(i64::from_be_bytes([
                        sign, sign, b[0], b[1], b[2], b[3], b[4], b[5],
                    ]))
                }
                6 => {
                    let b = take_bytes(payload, &mut b_pos, 8)?;
                    SqliteValue::Int(i64::from_be_bytes([
                        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                    ]))
                }
                7 => {
                    let b = take_bytes(payload, &mut b_pos, 8)?;
                    SqliteValue::Real(f64::from_be_bytes([
                        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                    ]))
                }
                8 => SqliteValue::Int(0),
                9 => SqliteValue::Int(1),
                10 | 11 => SqliteValue::Null,
                n if n >= 12 && n % 2 == 0 => {
                    let len = ((n - 12) / 2) as usize;
                    let b = take_bytes(payload, &mut b_pos, len)?;
                    SqliteValue::Blob(b.to_vec())
                }
                n => {
                    let len = ((n - 13) / 2) as usize;
                    let b = take_bytes(payload, &mut b_pos, len)?;
                    let s = self.decode_text(b);
                    SqliteValue::Text(s)
                }
            };
            values.push(val);
        }
        Ok(values)
    }

    fn decode_text(&self, bytes: &[u8]) -> String {
        match self.encoding {
            2 => {
                let mut units = Vec::with_capacity(bytes.len() / 2);
                let mut i = 0;
                while i + 1 < bytes.len() {
                    units.push(u16::from_le_bytes([bytes[i], bytes[i + 1]]));
                    i += 2;
                }
                String::from_utf16_lossy(&units)
            }
            3 => {
                let mut units = Vec::with_capacity(bytes.len() / 2);
                let mut i = 0;
                while i + 1 < bytes.len() {
                    units.push(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
                    i += 2;
                }
                String::from_utf16_lossy(&units)
            }
            _ => String::from_utf8_lossy(bytes).into_owned(),
        }
    }

    fn read_schema(&self) -> Result<Vec<SchemaItem>, FerrousDBError> {
        let rows = self.scan_table(1)?;
        let mut items = Vec::new();
        for (_, cols) in rows {
            if cols.len() < 5 {
                continue;
            }
            let kind = match &cols[0] {
                SqliteValue::Text(s) => s.clone(),
                _ => continue,
            };
            let name = match &cols[1] {
                SqliteValue::Text(s) => s.clone(),
                _ => continue,
            };
            let tbl_name = match &cols[2] {
                SqliteValue::Text(s) => s.clone(),
                _ => continue,
            };
            let rootpage = match &cols[3] {
                SqliteValue::Int(n) if *n >= 0 => *n as u32,
                _ => 0,
            };
            let sql = match &cols[4] {
                SqliteValue::Text(s) => s.clone(),
                _ => continue,
            };
            if name.starts_with("sqlite_") {
                continue;
            }
            items.push(SchemaItem {
                kind,
                name,
                tbl_name,
                rootpage,
                sql,
            });
        }
        Ok(items)
    }
}

fn read_varint(bytes: &[u8]) -> Result<(u64, usize), FerrousDBError> {
    let mut val = 0u64;
    for i in 0..9 {
        let &b = bytes.get(i).ok_or_else(|| {
            FerrousDBError::ParseError("Truncated varint in SQLite database".to_string())
        })?;
        if i == 8 {
            val = (val << 8) | u64::from(b);
            return Ok((val, 9));
        }
        val = (val << 7) | u64::from(b & 0x7f);
        if b & 0x80 == 0 {
            return Ok((val, i + 1));
        }
    }
    Ok((val, 9))
}

fn take_bytes<'a>(buf: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8], FerrousDBError> {
    let end = pos
        .checked_add(len)
        .ok_or_else(|| FerrousDBError::ParseError("SQLite record offset overflow".to_string()))?;
    if end > buf.len() {
        return Err(FerrousDBError::ParseError(
            "Truncated SQLite record payload".to_string(),
        ));
    }
    let slice = &buf[*pos..end];
    *pos = end;
    Ok(slice)
}

fn row_params<'a>(
    writable: &'a [(usize, &crate::ColumnSchema, bool)],
    (rowid, raw): &'a (i64, Vec<SqliteValue>),
) -> impl Iterator<Item = Param> + 'a {
    writable
        .iter()
        .map(move |(idx, col, ipk)| sqlite_val_to_param(raw.get(*idx), col, *rowid, *ipk))
}

fn sqlite_val_to_param(
    val: Option<&SqliteValue>,
    col: &crate::ColumnSchema,
    rowid: i64,
    is_integer_pk: bool,
) -> Param {
    let col_ty = col.data_type.to_ascii_uppercase();
    match val {
        None | Some(SqliteValue::Null) => {
            if is_integer_pk {
                Param::from(rowid)
            } else {
                Param::NULL
            }
        }
        Some(SqliteValue::Int(v)) => {
            if col_ty == "BOOLEAN" {
                Param::from(*v != 0)
            } else if col_ty == "REAL" {
                Param::from(*v as f64)
            } else {
                Param::from(*v)
            }
        }
        Some(SqliteValue::Real(v)) => Param::from(*v),
        Some(SqliteValue::Text(s)) => Param::from(s.as_str()),
        Some(SqliteValue::Blob(b)) => Param::from(b.as_slice()),
    }
}

fn is_single_integer_pk(schema: &TableSchema, col_idx: usize) -> bool {
    let pk_cols: Vec<usize> = schema
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            c.constraints
                .iter()
                .any(|con| matches!(con, Constraint::PrimaryKey))
        })
        .map(|(i, _)| i)
        .collect();
    pk_cols.len() == 1
        && pk_cols[0] == col_idx
        && schema.columns[col_idx]
            .data_type
            .eq_ignore_ascii_case("INTEGER")
}

pub(crate) fn import_sqlite_file(
    conn: &mut Connection,
    path: &Path,
) -> Result<SqliteImportReport, FerrousDBError> {
    let bytes = fs::read(path)?;
    import_sqlite_bytes(conn, &bytes)
}

pub(crate) fn import_sqlite_bytes(
    conn: &mut Connection,
    bytes: &[u8],
) -> Result<SqliteImportReport, FerrousDBError> {
    if conn.in_transaction() {
        return Err(FerrousDBError::ParseError(
            "Cannot import SQLite while a transaction is open; COMMIT or ROLLBACK first"
                .to_string(),
        ));
    }

    let sqlite = SqliteFile::parse(bytes)?;
    let items = sqlite.read_schema()?;

    let mut tables: Vec<SchemaItem> = Vec::new();
    let mut indexes: Vec<SchemaItem> = Vec::new();
    let mut views: Vec<SchemaItem> = Vec::new();
    let mut triggers: Vec<SchemaItem> = Vec::new();

    for item in items {
        match item.kind.as_str() {
            "table" => tables.push(item),
            "index" => indexes.push(item),
            "view" => views.push(item),
            "trigger" => triggers.push(item),
            _ => {}
        }
    }

    let mut report = SqliteImportReport::default();
    let mut created_tables: Vec<SchemaItem> = Vec::new();

    // Create tables in multiple passes so foreign-key parents are created before children.
    let mut pending = tables;
    loop {
        let mut next_pending = Vec::new();
        let mut progress = false;
        let mut pass_errors: BTreeMap<String, String> = BTreeMap::new();
        for item in pending {
            match conn.execute(&item.sql) {
                Ok(_) => {
                    report.tables_created += 1;
                    created_tables.push(item);
                    progress = true;
                }
                Err(err) => {
                    pass_errors.insert(item.name.clone(), err.to_string());
                    next_pending.push(item);
                }
            }
        }
        if !progress || next_pending.is_empty() {
            for item in next_pending {
                report.tables_skipped += 1;
                let msg = pass_errors
                    .get(&item.name)
                    .cloned()
                    .unwrap_or_else(|| "unsupported table definition".to_string());
                report
                    .warnings
                    .push(format!("table '{}': {msg}", item.name));
            }
            break;
        }
        pending = next_pending;
    }

    // Copy rows for each successfully created table in a single transaction per table.
    for item in &created_tables {
        if item.rootpage == 0 {
            continue;
        }
        let Some(schema) = conn.table_schema(&item.name)? else {
            continue;
        };
        let rows = match sqlite.scan_table(item.rootpage) {
            Ok(r) => r,
            Err(err) => {
                report
                    .warnings
                    .push(format!("table '{}' scan failed: {err}", item.name));
                continue;
            }
        };

        let writable: Vec<(usize, &crate::ColumnSchema, bool)> = schema
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                !c.constraints
                    .iter()
                    .any(|con| matches!(con, Constraint::Generated(_) | Constraint::Virtual(_)))
            })
            .map(|(idx, c)| (idx, c, is_single_integer_pk(&schema, idx)))
            .collect();

        if writable.is_empty() {
            continue;
        }
        let col_list = writable
            .iter()
            .map(|(_, c, _)| sql_name(&c.name))
            .collect::<Vec<_>>()
            .join(", ");
        let prefix = format!("INSERT INTO {} ({col_list}) VALUES", sql_name(&item.name));
        let tuple = format!("({})", vec!["?"; writable.len()].join(", "));
        let insert_sql = format!("{prefix} {tuple}");
        // Preserve per-row audit history and limits. A self-reference must
        // never see a parent that comes later in the input.
        let can_batch = rows.len() >= BATCH_ROWS
            && !conn.audit_enabled()
            && conn.limits().max_rows_affected.is_none()
            && !schema
                .foreign_keys()
                .iter()
                .any(|(_, fk)| fk.table.eq_ignore_ascii_case(&schema.name));
        let batch = if can_batch {
            let tuples = vec![tuple.as_str(); BATCH_ROWS].join(", ");
            conn.prepare(&format!("{prefix} {tuples}")).ok()
        } else {
            None
        };

        let mut table_err_samples: HashSet<String> = HashSet::new();
        conn.begin()?;
        let mut rows = rows.into_iter();
        while rows.len() > 0 {
            let group: Vec<_> = rows.by_ref().take(BATCH_ROWS).collect();
            if let Some(stmt) = batch.as_ref().filter(|_| group.len() == BATCH_ROWS) {
                // Avoid copying a whole batch of large blobs into parameters.
                let bytes: usize = group
                    .iter()
                    .flat_map(|(_, row)| row)
                    .map(|v| match v {
                        SqliteValue::Text(s) => s.len(),
                        SqliteValue::Blob(b) => b.len(),
                        _ => 0,
                    })
                    .sum();
                if bytes <= BATCH_BYTES {
                    let values = group.iter().flat_map(|row| row_params(&writable, row));
                    if stmt.execute_on(conn, values).is_ok() {
                        report.rows_copied += BATCH_ROWS as u64;
                        continue;
                    }
                }
            }
            // Failed statements roll back atomically. Replay in input order
            // to retain the original row ids, errors and successful inserts.
            for row in &group {
                if let Err(err) = conn.execute_with(&insert_sql, row_params(&writable, row)) {
                    let rowid = row.0;
                    report.rows_failed += 1;
                    let msg = err.to_string();
                    if table_err_samples.len() < 3 && table_err_samples.insert(msg.clone()) {
                        report
                            .warnings
                            .push(format!("table '{}' row {rowid}: {msg}", item.name));
                    }
                } else {
                    report.rows_copied += 1;
                }
            }
        }
        conn.commit()?;
    }

    // Create secondary indexes, views, and triggers last so triggers never fire during copy.
    for item in indexes {
        match conn.execute(&item.sql) {
            Ok(_) => report.indexes_created += 1,
            Err(err) => report
                .warnings
                .push(format!("index '{}': {err}", item.name)),
        }
    }
    for item in views {
        match conn.execute(&item.sql) {
            Ok(_) => report.views_created += 1,
            Err(err) => report.warnings.push(format!("view '{}': {err}", item.name)),
        }
    }
    for item in triggers {
        match conn.execute(&item.sql) {
            Ok(_) => report.triggers_created += 1,
            Err(err) => report
                .warnings
                .push(format!("trigger '{}': {err}", item.name)),
        }
    }

    Ok(report)
}

#[allow(dead_code)]
fn _unused_datatype_anchor(_: DataType) {}
