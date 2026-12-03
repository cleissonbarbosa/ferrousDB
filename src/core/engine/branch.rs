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

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    core::{
        engine::{
            database::{Connection, Database},
            safety::{
                datatype_to_json, now_epoch_ms, schema_diff_sql, validate_safe_name, RowChange,
            },
        },
        runtime::error_handling::FerrousDBError,
    },
    OpenOptions,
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

fn read_header_fingerprint(path: &Path) -> Option<[u8; 48]> {
    use std::io::Read;
    let mut f = fs::File::open(path).ok()?;
    let mut buf = [0u8; 48];
    f.read_exact(&mut buf).ok()?;
    Some(buf)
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
    let current = ensure_current_recorded(conn, &db_path, &dir)?;

    let target_file = branch_db_file(&dir, name);
    if target_file.exists() || name == current {
        return Err(FerrousDBError::ParseError(format!(
            "Branch '{name}' already exists"
        )));
    }

    copy_live_to(conn, &db_path, &target_file)?;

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

    // Save current live working copy back to the outgoing branch file unless
    // its checkpointed header fingerprint already matches the stored snapshot.
    let current_file = branch_db_file(&dir, &current);
    let clean_wal = conn
        .checkpoint(crate::CheckpointMode::Truncate)
        .map(|s| s.wal_frames == 0 || s.truncated)
        .unwrap_or(false);
    let live_fp = if clean_wal {
        read_header_fingerprint(&db_path)
    } else {
        None
    };
    let current_fp = read_header_fingerprint(&current_file);
    if live_fp.is_none() || live_fp != current_fp {
        copy_live_to(conn, &db_path, &current_file)?;
    }

    // Load target branch bytes atomically into the live database unless the
    // live file already holds the exact same image (e.g. switching right after
    // creating a branch from the current branch).
    let target_fp = read_header_fingerprint(&target_file);
    let len = if live_fp.is_some() && live_fp == target_fp {
        fs::metadata(&target_file)?.len()
    } else {
        let target_bytes = fs::read(&target_file)?;
        let len = target_bytes.len() as u64;
        conn.replace_database_bytes(&target_bytes)?;
        len
    };
    write_head(&dir, name)?;

    let meta = read_meta(&dir, name);
    Ok(BranchInfo {
        name: name.to_string(),
        current: true,
        parent: meta.as_ref().and_then(|m| m.parent.clone()),
        created_at_ms: meta.as_ref().map(|m| m.created_at_ms).unwrap_or(0),
        git_commit: meta.and_then(|m| m.git_commit),
        bytes: len,
    })
}

pub(crate) fn delete_branch(conn: &Connection, name: &str) -> Result<(), FerrousDBError> {
    validate_safe_name("branch", name)?;
    let db_path = require_file_path(conn)?;
    let dir = branches_dir_for(&db_path);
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
    fs::remove_file(&file)?;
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

struct LoadedBranch {
    schema: crate::SchemaSnapshot,
    tables: BTreeMap<String, BTreeMap<i64, Vec<Value>>>,
}

fn load_branch_state(
    live_conn: &Connection,
    dir: &Path,
    current: &str,
    name: &str,
) -> Result<LoadedBranch, FerrousDBError> {
    if name == current {
        return read_connection_state(live_conn);
    }
    let path = branch_db_file(dir, name);
    if !path.exists() {
        return Err(FerrousDBError::ParseError(format!(
            "Branch '{name}' not found"
        )));
    }
    let db = Database::open_with(
        &path,
        OpenOptions {
            read_only: true,
            ..OpenOptions::default()
        },
    )?;
    let conn = db.connect();
    read_connection_state(&conn)
}

fn read_connection_state(conn: &Connection) -> Result<LoadedBranch, FerrousDBError> {
    let schema = conn.schema_snapshot()?;
    let mut tables = BTreeMap::new();
    let mut table_names: Vec<&String> = schema.tables.keys().collect();
    table_names.sort_unstable();
    for table_name in table_names {
        let mut rows_map = BTreeMap::new();
        let mut offset = 0u64;
        const CHUNK: usize = 4096;
        loop {
            let chunk = conn.scan_table_window(table_name, offset, CHUNK)?;
            let got = chunk.len();
            if got == 0 {
                break;
            }
            offset += got as u64;
            for row in chunk {
                let vals = row.values.iter().map(datatype_to_json).collect();
                rows_map.insert(row.id, vals);
            }
            if got < CHUNK {
                break;
            }
        }
        tables.insert(table_name.clone(), rows_map);
    }
    Ok(LoadedBranch { schema, tables })
}
