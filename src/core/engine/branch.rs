//! Database branching and structural + row-level diffing (Phase 4).
//!
//! Branches live in a sibling directory `<db>.branches/` beside the database
//! file. The database file `<db>` itself is always the live working copy of
//! the active branch recorded in `<db>.branches/HEAD` (default `"main"`).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use ferrous_storage::pager::PageReader;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::{
    engine::{
        database::{Connection, Database},
        paged::{table_scan_all, CatalogState},
        safety::{datatype_to_json, now_epoch_ms, schema_diff_sql, validate_safe_name, RowChange},
    },
    expr::{names::sql_name, params::Param},
    runtime::{error_handling::FerrousDBError, lock::DatabaseLock},
    schema::{row::DataType, table::Constraint},
};

/// Default name of the primary branch.
pub const DEFAULT_BRANCH: &str = "main";

/// Metadata about a database branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchInfo {
    pub name: String,
    pub current: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub created_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_commit: Option<String>,
    pub bytes: u64,
}

/// Persisted JSON metadata sidecar `<db>.branches/<name>.meta.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BranchMeta {
    name: String,
    parent: Option<String>,
    created_at_ms: u64,
    git_commit: Option<String>,
}

/// Diff between two database branches: schema changes as SQL and row changes in
/// Phase 3's canonical [`RowChange`] form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BranchDiff {
    pub from: String,
    pub to: String,
    pub schema_changes: Vec<String>,
    pub row_changes: Vec<RowChange>,
}

impl BranchDiff {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

/// Strategy for resolving three-way branch merge conflicts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MergeStrategy {
    /// Abort the merge without applying any changes when a conflict is found.
    #[default]
    Fail,
    /// Keep the active (target) branch's version on conflicts.
    Ours,
    /// Overwrite the active (target) branch with the source branch's version on conflicts.
    Theirs,
}

/// A single conflict detected while merging a source branch into the active branch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MergeConflict {
    pub table: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_id: Option<i64>,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ours: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theirs: Option<Vec<Value>>,
}

/// Structured outcome of [`Connection::branch_merge`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MergeReport {
    pub source: String,
    pub target: String,
    pub strategy: MergeStrategy,
    pub preview: bool,
    pub applied: bool,
    pub schema_changes: Vec<String>,
    pub row_changes: Vec<RowChange>,
    pub conflicts: Vec<MergeConflict>,
}

impl MergeReport {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }
}

pub(crate) fn branches_dir_for(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".branches");
    PathBuf::from(os)
}

fn head_file(dir: &Path) -> PathBuf {
    dir.join("HEAD")
}

fn branch_db_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.ferrous"))
}

fn branch_base_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.base.ferrous"))
}

fn branch_meta_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.meta.json"))
}

fn read_head(dir: &Path) -> String {
    fs::read_to_string(head_file(dir))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_BRANCH.to_string())
}

fn write_head(dir: &Path, name: &str) -> Result<(), FerrousDBError> {
    fs::create_dir_all(dir)?;
    fs::write(head_file(dir), format!("{name}\n"))?;
    Ok(())
}

fn read_meta(dir: &Path, name: &str) -> Option<BranchMeta> {
    let text = fs::read_to_string(branch_meta_file(dir, name)).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_meta(dir: &Path, meta: &BranchMeta) -> Result<(), FerrousDBError> {
    let json = serde_json::to_string_pretty(meta)
        .map_err(|e| FerrousDBError::IoError(std::io::Error::other(e)))?;
    fs::write(branch_meta_file(dir, &meta.name), json)?;
    Ok(())
}

/// Resolves the current git commit SHA for `db_path` by reading `.git/HEAD`
/// directly (no subprocess spawn), returning `None` if outside a git work tree.
fn detect_git_commit(db_path: &Path) -> Option<String> {
    let start = if db_path.is_dir() {
        db_path.to_path_buf()
    } else {
        db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    };
    let start = fs::canonicalize(&start).unwrap_or(start);
    let mut cur = Some(start.as_path());
    let mut git_dir = None;
    while let Some(dir) = cur {
        let candidate = dir.join(".git");
        if candidate.is_dir() {
            git_dir = Some(candidate);
            break;
        }
        if candidate.is_file() {
            // Git worktree or submodule: `.git` file contains `gitdir: <path>`.
            if let Ok(text) = fs::read_to_string(&candidate) {
                if let Some(rest) = text.trim().strip_prefix("gitdir:") {
                    let p = PathBuf::from(rest.trim());
                    git_dir = Some(if p.is_absolute() { p } else { dir.join(p) });
                    break;
                }
            }
        }
        cur = dir.parent();
    }
    let git_dir = git_dir?;
    let head = fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(ref_path) = head.strip_prefix("ref:") {
        let ref_name = ref_path.trim();
        let loose = git_dir.join(ref_name);
        if let Ok(sha) = fs::read_to_string(&loose) {
            let sha = sha.trim();
            if !sha.is_empty() {
                return Some(sha.to_string());
            }
        }
        if let Ok(packed) = fs::read_to_string(git_dir.join("packed-refs")) {
            for line in packed.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                    continue;
                }
                if let Some((sha, name)) = line.split_once(' ') {
                    if name.trim() == ref_name {
                        return Some(sha.trim().to_string());
                    }
                }
            }
        }
        None
    } else if head.len() >= 7 && head.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(head.to_string())
    } else {
        None
    }
}

fn require_file_path(conn: &Connection) -> Result<PathBuf, FerrousDBError> {
    conn.path().map(Path::to_path_buf).ok_or_else(|| {
        FerrousDBError::ParseError(
            "Branches require a file-backed database (not :memory:)".to_string(),
        )
    })
}

/// Fast copy of the live database to `dest`: checkpoints the WAL so `db_path`
/// is self-contained, then uses `std::fs::copy` (kernel `copy_file_range` /
/// `clonefile` on Linux/macOS) when the WAL is empty, falling back to
/// `save_copy` if another reader prevented truncation.
fn copy_live_to(conn: &Connection, db_path: &Path, dest: &Path) -> Result<(), FerrousDBError> {
    if let Ok(stats) = conn.checkpoint(crate::CheckpointMode::Truncate) {
        if stats.wal_frames == 0 || stats.truncated {
            fs::copy(db_path, dest)?;
            return Ok(());
        }
    }
    conn.save_copy(dest)
}

fn ensure_current_recorded(
    conn: &Connection,
    db_path: &Path,
    dir: &Path,
) -> Result<String, FerrousDBError> {
    fs::create_dir_all(dir)?;
    let current = read_head(dir);
    if !head_file(dir).exists() {
        write_head(dir, &current)?;
    }
    let cur_file = branch_db_file(dir, &current);
    if !cur_file.exists() {
        copy_live_to(conn, db_path, &cur_file)?;
    }
    if !branch_meta_file(dir, &current).exists() {
        write_meta(
            dir,
            &BranchMeta {
                name: current.clone(),
                parent: None,
                created_at_ms: now_epoch_ms(),
                git_commit: detect_git_commit(db_path),
            },
        )?;
    }
    Ok(current)
}

pub(crate) fn create_branch(conn: &Connection, name: &str) -> Result<BranchInfo, FerrousDBError> {
    if conn.in_transaction() {
        return Err(FerrousDBError::ParseError(
            "Cannot create a branch while a transaction is open".to_string(),
        ));
    }
    validate_safe_name("branch", name)?;
    let db_path = require_file_path(conn)?;
    let dir = branches_dir_for(&db_path);
    fs::create_dir_all(&dir)?;
    let _metadata = DatabaseLock::acquire(&head_file(&dir))?;
    let current = ensure_current_recorded(conn, &db_path, &dir)?;

    let target_file = branch_db_file(&dir, name);
    if target_file.exists() || name == current {
        return Err(FerrousDBError::ParseError(format!(
            "Branch '{name}' already exists"
        )));
    }

    copy_live_to(conn, &db_path, &target_file)?;
    // Record an immutable ancestor snapshot for three-way merge using a
    // zero-copy hard link when possible (switch_branch unlinks before writing).
    let base_file = branch_base_file(&dir, name);
    let _ = fs::remove_file(&base_file);
    if fs::hard_link(&target_file, &base_file).is_err() {
        let _ = fs::copy(&target_file, &base_file);
    }

    let meta = BranchMeta {
        name: name.to_string(),
        parent: Some(current),
        created_at_ms: now_epoch_ms(),
        git_commit: detect_git_commit(&db_path),
    };
    write_meta(&dir, &meta)?;
    let bytes = fs::metadata(&target_file)?.len();

    Ok(BranchInfo {
        name: meta.name,
        current: false,
        parent: meta.parent,
        created_at_ms: meta.created_at_ms,
        git_commit: meta.git_commit,
        bytes,
    })
}

pub(crate) fn open_branch(conn: &Connection, name: &str) -> Result<Database, FerrousDBError> {
    validate_safe_name("branch", name)?;
    let dir = branches_dir_for(&require_file_path(conn)?);
    let missing = || FerrousDBError::ParseError(format!("Branch '{name}' not found"));
    if !dir.is_dir() {
        return Err(missing());
    }
    let _metadata = DatabaseLock::acquire(&head_file(&dir))?;
    if name == read_head(&dir) {
        return Err(FerrousDBError::ParseError(format!(
            "Branch '{name}' is the active branch; use Database::connect to open another connection to it"
        )));
    }
    let target = branch_db_file(&dir, name);
    if !target.is_file() || (name.ends_with(".base") && read_meta(&dir, name).is_none()) {
        return Err(missing());
    }
    let lock = DatabaseLock::acquire(&target)?;
    if !conn.is_read_only() {
        detach_merge_base(&branch_base_file(&dir, name))?;
    }
    conn.open_branch_file(&target, lock)
}

/// The original merge base can share an inode with the initially inactive
/// branch. A writable branch pager can checkpoint in place, so preserve
/// that merge base as its own file before opening the pager.
fn detach_merge_base(base: &Path) -> Result<(), FerrousDBError> {
    let metadata = match fs::metadata(base) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() == 1 {
            return Ok(());
        }
    }
    #[cfg(not(unix))]
    let _ = metadata;

    let copy = base.with_extension("copying");
    fs::copy(base, &copy)?;
    fs::rename(&copy, base)?;
    Ok(())
}

pub(crate) fn list_branches(conn: &Connection) -> Result<Vec<BranchInfo>, FerrousDBError> {
    let db_path = require_file_path(conn)?;
    let dir = branches_dir_for(&db_path);
    let current = read_head(&dir);
    let mut names = BTreeSet::new();
    names.insert(current.clone());

    if dir.is_dir() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if file_name.ends_with(".base.ferrous") {
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) == Some("ferrous") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    names.insert(stem.to_string());
                }
            }
        }
    }

    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let is_current = name == current;
        let meta = read_meta(&dir, &name);
        let file = if is_current && db_path.exists() {
            db_path.clone()
        } else {
            branch_db_file(&dir, &name)
        };
        let bytes = fs::metadata(&file).map(|m| m.len()).unwrap_or(0);
        out.push(BranchInfo {
            name: name.clone(),
            current: is_current,
            parent: meta.as_ref().and_then(|m| m.parent.clone()),
            created_at_ms: meta.as_ref().map(|m| m.created_at_ms).unwrap_or(0),
            git_commit: meta.and_then(|m| m.git_commit),
            bytes,
        });
    }
    Ok(out)
}

pub(crate) fn switch_branch(
    conn: &mut Connection,
    name: &str,
) -> Result<BranchInfo, FerrousDBError> {
    if conn.in_transaction() {
        return Err(FerrousDBError::ParseError(
            "Cannot switch branches while a transaction is open; COMMIT or ROLLBACK first"
                .to_string(),
        ));
    }
    validate_safe_name("branch", name)?;
    let db_path = require_file_path(conn)?;
    let dir = branches_dir_for(&db_path);
    fs::create_dir_all(&dir)?;
    let _metadata = DatabaseLock::acquire(&head_file(&dir))?;
    let current = ensure_current_recorded(conn, &db_path, &dir)?;

    if current == name {
        let meta = read_meta(&dir, name);
        let bytes = fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
        return Ok(BranchInfo {
            name: name.to_string(),
            current: true,
            parent: meta.as_ref().and_then(|m| m.parent.clone()),
            created_at_ms: meta.as_ref().map(|m| m.created_at_ms).unwrap_or(0),
            git_commit: meta.and_then(|m| m.git_commit),
            bytes,
        });
    }

    let target_file = branch_db_file(&dir, name);
    if !target_file.exists() {
        return Err(FerrousDBError::ParseError(format!(
            "Branch '{name}' not found"
        )));
    }
    if conn.is_read_only() {
        return Err(FerrousDBError::ReadOnly);
    }
    let target = conn.open_branch_file(&target_file, DatabaseLock::acquire(&target_file)?)?;
    // A standalone connection may have left committed WAL frames behind,
    // for example if its process stopped abruptly. Fold them into the stored
    // branch before it becomes the live working copy.
    let stats = target.checkpoint(crate::CheckpointMode::Truncate)?;
    if stats.wal_frames > 0 && !stats.truncated {
        return Err(FerrousDBError::Busy);
    }

    let target_bytes = target.to_bytes()?;
    // Two branches can have identical headers and different page contents.
    // Replace the stored outgoing image as a file to keep its ancestor intact.
    let current_file = branch_db_file(&dir, &current);
    let staged = current_file.with_extension("switching");
    conn.save_copy(&staged)?;
    fs::rename(&staged, &current_file)?;
    conn.replace_database_bytes(&target_bytes)?;
    write_head(&dir, name)?;

    let meta = read_meta(&dir, name);
    Ok(BranchInfo {
        name: name.to_string(),
        current: true,
        parent: meta.as_ref().and_then(|m| m.parent.clone()),
        created_at_ms: meta.as_ref().map(|m| m.created_at_ms).unwrap_or(0),
        git_commit: meta.and_then(|m| m.git_commit),
        bytes: target_bytes.len() as u64,
    })
}

pub(crate) fn delete_branch(conn: &Connection, name: &str) -> Result<(), FerrousDBError> {
    validate_safe_name("branch", name)?;
    let db_path = require_file_path(conn)?;
    let dir = branches_dir_for(&db_path);
    let _metadata = dir
        .is_dir()
        .then(|| DatabaseLock::acquire(&head_file(&dir)))
        .transpose()?;
    let current = read_head(&dir);
    if name == current {
        return Err(FerrousDBError::ParseError(format!(
            "Cannot delete the active branch '{name}'; switch to another branch first"
        )));
    }
    let file = branch_db_file(&dir, name);
    if !file.exists() {
        return Err(FerrousDBError::ParseError(format!(
            "Branch '{name}' not found"
        )));
    }
    let _branch = DatabaseLock::acquire(&file)?;
    fs::remove_file(&file)?;
    let _ = fs::remove_file(branch_base_file(&dir, name));
    let _ = fs::remove_file(branch_meta_file(&dir, name));
    let mut wal_os = file.as_os_str().to_os_string();
    wal_os.push(".wal");
    let _ = fs::remove_file(PathBuf::from(wal_os));
    Ok(())
}

pub(crate) fn diff_branches(
    conn: &Connection,
    from: &str,
    to: &str,
) -> Result<BranchDiff, FerrousDBError> {
    validate_safe_name("branch", from)?;
    validate_safe_name("branch", to)?;
    let db_path = require_file_path(conn)?;
    let dir = branches_dir_for(&db_path);
    let _metadata = dir
        .is_dir()
        .then(|| DatabaseLock::acquire(&head_file(&dir)))
        .transpose()?;
    let current = read_head(&dir);

    let from_state = load_branch_state(conn, &dir, &current, from)?;
    let to_state = load_branch_state(conn, &dir, &current, to)?;

    let schema_changes = schema_diff_sql(&from_state.schema, &to_state.schema);
    let mut row_changes = Vec::new();

    let mut all_tables: BTreeSet<&String> = BTreeSet::new();
    all_tables.extend(from_state.tables.keys());
    all_tables.extend(to_state.tables.keys());

    for table_name in all_tables {
        let from_rows = from_state.tables.get(table_name);
        let to_rows = to_state.tables.get(table_name);
        match (from_rows, to_rows) {
            (Some(a), None) => {
                for (&row_id, vals) in a {
                    row_changes.push(RowChange::Delete {
                        table: table_name.clone(),
                        row_id,
                        old: vals.clone(),
                    });
                }
            }
            (None, Some(b)) => {
                for (&row_id, vals) in b {
                    row_changes.push(RowChange::Insert {
                        table: table_name.clone(),
                        row_id,
                        values: vals.clone(),
                    });
                }
            }
            (Some(a), Some(b)) => {
                let mut ids = BTreeSet::new();
                ids.extend(a.keys().copied());
                ids.extend(b.keys().copied());
                for row_id in ids {
                    match (a.get(&row_id), b.get(&row_id)) {
                        (Some(old), None) => row_changes.push(RowChange::Delete {
                            table: table_name.clone(),
                            row_id,
                            old: old.clone(),
                        }),
                        (None, Some(new)) => row_changes.push(RowChange::Insert {
                            table: table_name.clone(),
                            row_id,
                            values: new.clone(),
                        }),
                        (Some(old), Some(new)) if old != new => {
                            row_changes.push(RowChange::Update {
                                table: table_name.clone(),
                                row_id,
                                old: old.clone(),
                                new: new.clone(),
                            })
                        }
                        _ => {}
                    }
                }
            }
            (None, None) => {}
        }
    }

    Ok(BranchDiff {
        from: from.to_string(),
        to: to.to_string(),
        schema_changes,
        row_changes,
    })
}

pub(crate) struct LoadedBranch {
    schema: crate::SchemaSnapshot,
    tables: BTreeMap<String, BTreeMap<i64, Vec<Value>>>,
    raw_tables: BTreeMap<String, BTreeMap<i64, Vec<Option<DataType>>>>,
}

fn load_branch_state(
    live_conn: &Connection,
    dir: &Path,
    current: &str,
    name: &str,
) -> Result<LoadedBranch, FerrousDBError> {
    if name == current {
        return live_conn.branch_state();
    }
    let path = branch_db_file(dir, name);
    if !path.exists() {
        return Err(FerrousDBError::ParseError(format!(
            "Branch '{name}' not found"
        )));
    }
    load_file_state(live_conn, &path)
}

/// What the branch file at `path` holds, opened as `live_conn`'s database is
/// opened: with its key when it is encrypted.
fn load_file_state(live_conn: &Connection, path: &Path) -> Result<LoadedBranch, FerrousDBError> {
    let db = live_conn.open_beside(path)?;
    db.connect().branch_state()
}

impl LoadedBranch {
    pub(crate) fn read<R: PageReader>(
        reader: &R,
        catalog: &CatalogState,
    ) -> Result<Self, FerrousDBError> {
        let schema = catalog.snapshot();
        let mut tables = BTreeMap::new();
        let mut raw_tables = BTreeMap::new();
        for (table_name, meta) in catalog.tables.iter() {
            let mut rows_map = BTreeMap::new();
            let mut raw_map = BTreeMap::new();
            for row in table_scan_all(reader, meta)? {
                let vals = row.values.iter().map(datatype_to_json).collect();
                rows_map.insert(row.id, vals);
                raw_map.insert(row.id, row.values);
            }
            tables.insert(table_name.clone(), rows_map);
            raw_tables.insert(table_name.clone(), raw_map);
        }
        Ok(Self {
            schema,
            tables,
            raw_tables,
        })
    }
}

fn rows_logically_equal(
    base: Option<&Vec<Option<DataType>>>,
    other: Option<&Vec<Option<DataType>>>,
) -> bool {
    match (base, other) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            let min_len = a.len().min(b.len());
            if a[..min_len] != b[..min_len] {
                return false;
            }
            a[min_len..].iter().all(Option::is_none) && b[min_len..].iter().all(Option::is_none)
        }
        _ => false,
    }
}

fn datatype_to_param(val: &Option<DataType>) -> Param {
    Param::from(val.clone())
}

fn writable_columns(table: &crate::TableSchema) -> Vec<(usize, String)> {
    table
        .columns
        .iter()
        .enumerate()
        .filter(|(_, col)| {
            !col.constraints
                .iter()
                .any(|c| matches!(c, Constraint::Generated(_) | Constraint::Virtual(_)))
        })
        .map(|(idx, col)| (idx, col.name.clone()))
        .collect()
}

enum PlannedRowOp {
    Insert {
        table: String,
        row_id: i64,
        raw: Vec<Option<DataType>>,
        json: Vec<Value>,
    },
    Update {
        table: String,
        row_id: i64,
        raw: Vec<Option<DataType>>,
        old_json: Vec<Value>,
        new_json: Vec<Value>,
    },
    Delete {
        table: String,
        row_id: i64,
        old_json: Vec<Value>,
    },
}

pub(crate) fn merge_branch(
    conn: &mut Connection,
    source: &str,
    strategy: MergeStrategy,
    preview: bool,
) -> Result<MergeReport, FerrousDBError> {
    if conn.in_transaction() {
        return Err(FerrousDBError::ParseError(
            "Cannot merge a branch while a transaction is open; COMMIT or ROLLBACK first"
                .to_string(),
        ));
    }
    validate_safe_name("branch", source)?;
    let db_path = require_file_path(conn)?;
    let dir = branches_dir_for(&db_path);
    fs::create_dir_all(&dir)?;
    let _metadata = DatabaseLock::acquire(&head_file(&dir))?;
    let target = ensure_current_recorded(conn, &db_path, &dir)?;

    if source == target {
        return Err(FerrousDBError::ParseError(format!(
            "Cannot merge branch '{source}' into itself"
        )));
    }

    let source_state = load_branch_state(conn, &dir, &target, source)?;
    let target_state = conn.branch_state()?;
    let base_file = branch_base_file(&dir, source);
    let base_state = if base_file.exists() {
        load_file_state(conn, &base_file)?
    } else {
        // Fallback when merging a legacy branch created without a `.base.ferrous` ancestor.
        conn.branch_state()?
    };

    let mut conflicts = Vec::new();
    let mut schema_changes: Vec<String> = Vec::new();
    let mut dropped_tables: BTreeSet<String> = BTreeSet::new();

    // 1. Three-way schema merge for tables.
    let mut all_tables: BTreeSet<String> = BTreeSet::new();
    all_tables.extend(base_state.schema.tables.keys().cloned());
    all_tables.extend(target_state.schema.tables.keys().cloned());
    all_tables.extend(source_state.schema.tables.keys().cloned());

    let mut effective_source_tables: BTreeMap<String, crate::TableSchema> = BTreeMap::new();
    for tname in &all_tables {
        let b = base_state.schema.tables.get(tname);
        let o = target_state.schema.tables.get(tname);
        let t = source_state.schema.tables.get(tname);

        match (b, o, t) {
            (None, None, Some(ts)) => {
                schema_changes.push(ts.to_sql());
                effective_source_tables.insert(tname.clone(), ts.clone());
            }
            (None, Some(os), Some(ts)) => {
                if os != ts {
                    conflicts.push(MergeConflict {
                        table: tname.clone(),
                        kind: "schema_add_conflict".to_string(),
                        row_id: None,
                        detail: format!(
                            "Table '{tname}' was added on both '{target}' and '{source}' with different definitions"
                        ),
                        ours: None,
                        theirs: None,
                    });
                    if strategy == MergeStrategy::Theirs {
                        schema_changes.push(format!("DROP TABLE {}", sql_name(tname)));
                        schema_changes.push(ts.to_sql());
                        effective_source_tables.insert(tname.clone(), ts.clone());
                    }
                } else {
                    effective_source_tables.insert(tname.clone(), ts.clone());
                }
            }
            (Some(bs), Some(os), None) => {
                if bs == os {
                    schema_changes.push(format!("DROP TABLE {}", sql_name(tname)));
                    dropped_tables.insert(tname.clone());
                } else {
                    conflicts.push(MergeConflict {
                        table: tname.clone(),
                        kind: "schema_drop_conflict".to_string(),
                        row_id: None,
                        detail: format!(
                            "Table '{tname}' was dropped on '{source}' but modified on '{target}'"
                        ),
                        ours: None,
                        theirs: None,
                    });
                    if strategy == MergeStrategy::Theirs {
                        schema_changes.push(format!("DROP TABLE {}", sql_name(tname)));
                        dropped_tables.insert(tname.clone());
                    }
                }
            }
            (Some(bs), Some(os), Some(ts)) => {
                if ts != bs {
                    if os == bs {
                        // Compute additive column changes if possible.
                        let base_cols: BTreeSet<&str> =
                            bs.columns.iter().map(|c| c.name.as_str()).collect();
                        let src_cols: BTreeSet<&str> =
                            ts.columns.iter().map(|c| c.name.as_str()).collect();
                        if base_cols.is_subset(&src_cols) {
                            for col in &ts.columns {
                                if !base_cols.contains(col.name.as_str()) {
                                    schema_changes.push(format!(
                                        "ALTER TABLE {} ADD COLUMN {}",
                                        sql_name(tname),
                                        col.to_sql()
                                    ));
                                }
                            }
                            effective_source_tables.insert(tname.clone(), ts.clone());
                        } else {
                            conflicts.push(MergeConflict {
                                table: tname.clone(),
                                kind: "schema_alter_unsupported".to_string(),
                                row_id: None,
                                detail: format!(
                                    "Table '{tname}' had non-additive schema changes on '{source}' that require manual migration"
                                ),
                                ours: None,
                                theirs: None,
                            });
                        }
                    } else if os != ts {
                        conflicts.push(MergeConflict {
                            table: tname.clone(),
                            kind: "schema_modify_conflict".to_string(),
                            row_id: None,
                            detail: format!(
                                "Table '{tname}' schema was modified on both '{target}' and '{source}'"
                            ),
                            ours: None,
                            theirs: None,
                        });
                    } else {
                        effective_source_tables.insert(tname.clone(), ts.clone());
                    }
                } else {
                    effective_source_tables.insert(tname.clone(), os.clone());
                }
            }
            _ => {}
        }
    }

    // Indexes, views, and triggers added on source relative to base/target.
    for (idx_name, idx) in &source_state.schema.indexes {
        if !base_state.schema.indexes.contains_key(idx_name)
            && !target_state.schema.indexes.contains_key(idx_name)
            && !dropped_tables.contains(&idx.table)
        {
            schema_changes.push(format!(
                "CREATE INDEX {} ON {} {}",
                sql_name(idx_name),
                sql_name(&idx.table),
                idx.on_sql()
            ));
        }
    }
    for (vname, view) in &source_state.schema.views {
        if !base_state.schema.views.contains_key(vname)
            && !target_state.schema.views.contains_key(vname)
        {
            schema_changes.push(view.to_sql());
        }
    }
    for (tr_name, trig) in &source_state.schema.triggers {
        if !base_state.schema.triggers.contains_key(tr_name)
            && !target_state.schema.triggers.contains_key(tr_name)
            && !dropped_tables.contains(&trig.table)
        {
            schema_changes.push(trig.to_sql());
        }
    }

    // 2. Three-way row merge.
    let mut planned_ops: Vec<PlannedRowOp> = Vec::new();
    let empty_raw: BTreeMap<i64, Vec<Option<DataType>>> = BTreeMap::new();
    let empty_json: BTreeMap<i64, Vec<Value>> = BTreeMap::new();

    for tname in &all_tables {
        if dropped_tables.contains(tname) || !effective_source_tables.contains_key(tname) {
            continue;
        }
        let b_rows = base_state.raw_tables.get(tname).unwrap_or(&empty_raw);
        let o_rows = target_state.raw_tables.get(tname).unwrap_or(&empty_raw);
        let t_rows = source_state.raw_tables.get(tname).unwrap_or(&empty_raw);
        let o_json = target_state.tables.get(tname).unwrap_or(&empty_json);
        let t_json = source_state.tables.get(tname).unwrap_or(&empty_json);

        let mut row_ids = BTreeSet::new();
        row_ids.extend(b_rows.keys().copied());
        row_ids.extend(o_rows.keys().copied());
        row_ids.extend(t_rows.keys().copied());

        for row_id in row_ids {
            let b = b_rows.get(&row_id);
            let o = o_rows.get(&row_id);
            let t = t_rows.get(&row_id);

            if rows_logically_equal(b, t) || rows_logically_equal(o, t) {
                continue;
            }
            if rows_logically_equal(b, o) {
                match (o, t) {
                    (None, Some(new_raw)) => planned_ops.push(PlannedRowOp::Insert {
                        table: tname.clone(),
                        row_id,
                        raw: new_raw.clone(),
                        json: t_json.get(&row_id).cloned().unwrap_or_default(),
                    }),
                    (Some(_), Some(new_raw)) => planned_ops.push(PlannedRowOp::Update {
                        table: tname.clone(),
                        row_id,
                        raw: new_raw.clone(),
                        old_json: o_json.get(&row_id).cloned().unwrap_or_default(),
                        new_json: t_json.get(&row_id).cloned().unwrap_or_default(),
                    }),
                    (Some(_), None) => planned_ops.push(PlannedRowOp::Delete {
                        table: tname.clone(),
                        row_id,
                        old_json: o_json.get(&row_id).cloned().unwrap_or_default(),
                    }),
                    (None, None) => {}
                }
            } else {
                // True three-way conflict: both target and source changed this row differently.
                conflicts.push(MergeConflict {
                    table: tname.clone(),
                    kind: "row_conflict".to_string(),
                    row_id: Some(row_id),
                    detail: format!(
                        "Row {row_id} in '{tname}' was modified on both '{target}' and '{source}'"
                    ),
                    ours: o_json.get(&row_id).cloned(),
                    theirs: t_json.get(&row_id).cloned(),
                });
                if strategy == MergeStrategy::Theirs {
                    match (o, t) {
                        (None, Some(new_raw)) => planned_ops.push(PlannedRowOp::Insert {
                            table: tname.clone(),
                            row_id,
                            raw: new_raw.clone(),
                            json: t_json.get(&row_id).cloned().unwrap_or_default(),
                        }),
                        (Some(_), Some(new_raw)) => planned_ops.push(PlannedRowOp::Update {
                            table: tname.clone(),
                            row_id,
                            raw: new_raw.clone(),
                            old_json: o_json.get(&row_id).cloned().unwrap_or_default(),
                            new_json: t_json.get(&row_id).cloned().unwrap_or_default(),
                        }),
                        (Some(_), None) => planned_ops.push(PlannedRowOp::Delete {
                            table: tname.clone(),
                            row_id,
                            old_json: o_json.get(&row_id).cloned().unwrap_or_default(),
                        }),
                        (None, None) => {}
                    }
                }
            }
        }
    }

    let row_changes: Vec<RowChange> = planned_ops
        .iter()
        .map(|op| match op {
            PlannedRowOp::Insert {
                table,
                row_id,
                json,
                ..
            } => RowChange::Insert {
                table: table.clone(),
                row_id: *row_id,
                values: json.clone(),
            },
            PlannedRowOp::Update {
                table,
                row_id,
                old_json,
                new_json,
                ..
            } => RowChange::Update {
                table: table.clone(),
                row_id: *row_id,
                old: old_json.clone(),
                new: new_json.clone(),
            },
            PlannedRowOp::Delete {
                table,
                row_id,
                old_json,
            } => RowChange::Delete {
                table: table.clone(),
                row_id: *row_id,
                old: old_json.clone(),
            },
        })
        .collect();

    let should_apply = !preview && (conflicts.is_empty() || strategy != MergeStrategy::Fail);

    // Enforce engine-level limits before applying.
    if should_apply {
        let limits = conn.limits().clone();
        if !schema_changes.is_empty() && !limits.allow_schema {
            return Err(FerrousDBError::LimitExceeded(
                "schema changes during branch merge are disallowed by connection limits"
                    .to_string(),
            ));
        }
        if schema_changes
            .iter()
            .any(|s| s.to_ascii_uppercase().starts_with("DROP "))
            && !limits.allow_drop
        {
            return Err(FerrousDBError::LimitExceeded(
                "DROP statements during branch merge are disallowed by connection limits"
                    .to_string(),
            ));
        }
        if !planned_ops.is_empty() && !limits.allow_write {
            return Err(FerrousDBError::LimitExceeded(
                "write statements during branch merge are disallowed by connection limits"
                    .to_string(),
            ));
        }
        if let Some(max_rows) = limits.max_rows_affected {
            if planned_ops.len() > max_rows {
                return Err(FerrousDBError::LimitExceeded(format!(
                    "branch merge would modify {} rows, exceeding max_rows_affected ({max_rows})",
                    planned_ops.len()
                )));
            }
        }
    }

    if should_apply && (!schema_changes.is_empty() || !planned_ops.is_empty()) {
        conn.begin()?;
        let apply_res: Result<(), FerrousDBError> = (|| {
            for sql in &schema_changes {
                conn.execute(sql)?;
            }
            for op in &planned_ops {
                match op {
                    PlannedRowOp::Insert { table, raw, .. } => {
                        let schema = effective_source_tables
                            .get(table)
                            .ok_or_else(|| FerrousDBError::TableNotFound(table.clone()))?;
                        let cols = writable_columns(schema);
                        let col_list = cols
                            .iter()
                            .map(|(_, n)| sql_name(n))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let placeholders = vec!["?"; cols.len()].join(", ");
                        let params: Vec<Param> = cols
                            .iter()
                            .map(|(i, _)| datatype_to_param(raw.get(*i).unwrap_or(&None)))
                            .collect();
                        let sql = format!(
                            "INSERT INTO {} ({col_list}) VALUES ({placeholders})",
                            sql_name(table)
                        );
                        conn.execute_with(&sql, params)?;
                    }
                    PlannedRowOp::Update {
                        table, row_id, raw, ..
                    } => {
                        let schema = effective_source_tables
                            .get(table)
                            .ok_or_else(|| FerrousDBError::TableNotFound(table.clone()))?;
                        let cols = writable_columns(schema);
                        let sets = cols
                            .iter()
                            .map(|(_, n)| format!("{} = ?", sql_name(n)))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let mut params: Vec<Param> = cols
                            .iter()
                            .map(|(i, _)| datatype_to_param(raw.get(*i).unwrap_or(&None)))
                            .collect();
                        params.push(Param::from(*row_id));
                        let sql = format!("UPDATE {} SET {sets} WHERE rowid = ?", sql_name(table));
                        conn.execute_with(&sql, params)?;
                    }
                    PlannedRowOp::Delete { table, row_id, .. } => {
                        let sql = format!("DELETE FROM {} WHERE rowid = ?", sql_name(table));
                        conn.execute_with(&sql, [Param::from(*row_id)])?;
                    }
                }
            }
            Ok(())
        })();

        if let Err(err) = apply_res {
            let _ = conn.rollback();
            return Err(err);
        }
        conn.commit()?;
    }

    Ok(MergeReport {
        source: source.to_string(),
        target,
        strategy,
        preview,
        applied: should_apply,
        schema_changes,
        row_changes,
        conflicts,
    })
}
