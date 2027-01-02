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
        database::{materialize_schema_only, Connection, Database},
        db::FerrousDB,
        paged::{table_scan_all, CatalogState},
        safety::{datatype_to_json, now_epoch_ms, schema_diff_sql, validate_safe_name, RowChange},
    },
    expr::names::sql_name,
    runtime::{error_handling::FerrousDBError, lock::DatabaseLock},
    schema::row::DataType,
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
    /// When its snapshot was taken, if not as it was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot_at_ms: Option<u64>,
    /// Greater than that of every branch there was when it was made. The times
    /// do not tell which of two was made first: both may be of the same
    /// millisecond, and a clock can be set back. Versions before this one
    /// wrote only the times.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    order: Option<u64>,
    /// The order of the branch that its snapshot was taken for, if not for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot_order: Option<u64>,
}

impl BranchMeta {
    /// What is written of a branch of the database at `db_path` that is made
    /// now.
    fn new(db_path: &Path, name: &str, parent: Option<String>) -> Result<Self, FerrousDBError> {
        let created_at_ms = now_epoch_ms();
        let others = all_metas(&branches_dir_for(db_path))?;
        let last = others.iter().map(Self::order).max();
        // Never less than the time, which is the order of those that an
        // earlier version makes beside it.
        let order = last.map_or(0, |last| last.saturating_add(1));
        Ok(BranchMeta {
            name: name.to_string(),
            parent,
            created_at_ms,
            git_commit: detect_git_commit(db_path),
            snapshot_at_ms: None,
            order: Some(order.max(created_at_ms)),
            snapshot_order: None,
        })
    }

    fn order(&self) -> u64 {
        self.order.unwrap_or(self.created_at_ms)
    }

    fn snapshot_order(&self) -> u64 {
        let passed_on = self.snapshot_order.or(self.snapshot_at_ms);
        passed_on.unwrap_or_else(|| self.order())
    }

    /// Whether `other`, which has the name of its parent, is its parent:
    /// another one may have taken the name since its snapshot was taken.
    fn is_made_from(&self, other: &BranchMeta) -> bool {
        other.order() <= self.snapshot_order()
    }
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
    /// Apply nothing when there is any conflict.
    #[default]
    Fail,
    /// Keep the active (target) branch's version on conflicts. It settles them all.
    Ours,
    /// Take the source branch's version on conflicts.
    ///
    /// Where the source branch has no version that would do, nothing is applied: with a
    /// `schema_modify_conflict`, `schema_alter_unsupported`, `schema_change_refused` or
    /// `unique_index_conflict`, and with a `unique_conflict` between its own rows.
    Theirs,
}

/// A single conflict detected while merging a source branch into the active branch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MergeConflict {
    pub table: String,
    /// What is in conflict:
    ///
    /// - `row_conflict`: both branches changed or deleted a row, or added one with the same
    ///   primary key, each in its way.
    /// - `unique_conflict`: rows of the two would have the same in a primary key, a `UNIQUE`
    ///   or a unique index of the target.
    /// - `schema_add_conflict`, `schema_drop_conflict`, `schema_modify_conflict`: both made a
    ///   table of this name, one dropped what the other changed, or both changed it. The last
    ///   is also told when the source has values in a column that the target dropped or gave
    ///   another type.
    /// - `schema_alter_unsupported`: the source changed a table in another way than with new
    ///   columns.
    /// - `index_add_conflict`, `index_drop_conflict`, `index_modify_conflict`, and the same
    ///   with `view_` and `trigger_`.
    /// - `schema_change_refused`: a change of the source cannot be made on the target.
    /// - `unique_index_conflict`: the merged rows would repeat a value in an index that the
    ///   source made unique.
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
    /// Whether the merge was made. When it was not, nothing changed.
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

pub(super) fn head_file(dir: &Path) -> PathBuf {
    dir.join("HEAD")
}

fn branch_db_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.ferrous"))
}

pub(super) fn branch_base_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.base.ferrous"))
}

/// The branches that one comes from.
struct Lineage {
    /// Itself, the one that it was made from, the one that this was made from,
    /// and so on.
    names: Vec<String>,
    /// How each of them was made from the next one.
    made: Vec<BranchMeta>,
    /// Whether the last one was made from another that is not there any more.
    cut: bool,
}

impl Lineage {
    fn of(dir: &Path, name: &str) -> Self {
        let mut line = Lineage {
            names: vec![name.to_string()],
            made: Vec::new(),
            cut: false,
        };
        let mut next = read_meta(dir, name);
        while let Some(meta) = next {
            let Some(parent) = meta.parent.clone() else {
                break;
            };
            next = read_meta(dir, &parent);
            let is_another = |other: &BranchMeta| !meta.is_made_from(other);
            line.cut = next.as_ref().is_none_or(is_another);
            if line.names.contains(&parent) || next.as_ref().is_some_and(is_another) {
                line.cut = true;
                break;
            }
            line.names.push(parent);
            line.made.push(meta);
        }
        line
    }
}

/// The snapshot from which a merge of `source` into `target` tells what each
/// of them changed: the last that there is of what is in both. It is of the
/// nearest branch that both come from, which may be one of the two.
pub(super) fn merge_base_file(
    dir: &Path,
    source: &str,
    target: &str,
) -> Result<PathBuf, FerrousDBError> {
    let [from, into] = [source, target].map(|name| Lineage::of(dir, name));
    let common = (into.names.iter().enumerate())
        .find_map(|(at, name)| Some((from.names.iter().position(|one| one == name)?, at)));
    let Some((of_source, of_target)) = common else {
        if !from.cut && !into.cut {
            return Ok(branch_base_file(dir, source));
        }
        return Err(FerrousDBError::ParseError(format!(
            "Cannot merge branch '{source}' into '{target}': a branch that they come from was \
             deleted, and nothing tells what each of them changed since. Compare them with .diff \
             {target} {source}, and make the changes that are wanted on '{target}'"
        )));
    };
    // What both have of it is what the first of them that was made from it has.
    let made = |line: &Lineage, at: usize| line.made.get(at.checked_sub(1)?).cloned();
    let first = (made(&from, of_source).into_iter())
        .chain(made(&into, of_target))
        .filter(|meta| branch_base_file(dir, &meta.name).exists())
        .min_by_key(BranchMeta::snapshot_order);
    let name = first.map_or(source.to_string(), |meta| meta.name);
    Ok(branch_base_file(dir, &name))
}

/// Leaves the branches that were made from this one, which is deleted, as made
/// from the one that it was made from, with its snapshot: what it changed is
/// in them, and is theirs now.
fn pass_on_merge_base(dir: &Path, deleted: &str) -> Result<(), FerrousDBError> {
    let base = branch_base_file(dir, deleted);
    let Some(meta) = read_meta(dir, deleted).filter(|_| base.exists()) else {
        return Ok(());
    };
    for mut child in all_metas(dir)? {
        if child.parent.as_deref() != Some(deleted) || !child.is_made_from(&meta) {
            continue;
        }
        let of_child = branch_base_file(dir, &child.name);
        let copy = of_child.with_extension("copying");
        let _ = fs::remove_file(&copy);
        if fs::hard_link(&base, &copy).is_err() {
            fs::copy(&base, &copy)?;
        }
        fs::rename(&copy, &of_child)?;
        child.parent.clone_from(&meta.parent);
        child.snapshot_at_ms = meta.snapshot_at_ms.or(Some(meta.created_at_ms));
        child.snapshot_order = Some(meta.snapshot_order());
        write_meta(dir, &child)?;
    }
    Ok(())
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

/// What is written of every branch that there is.
fn all_metas(dir: &Path) -> Result<Vec<BranchMeta>, FerrousDBError> {
    let mut metas = Vec::new();
    for entry in fs::read_dir(dir)? {
        let file = entry?.file_name();
        let name = file
            .to_str()
            .and_then(|file| file.strip_suffix(".meta.json"));
        metas.extend(name.and_then(|name| read_meta(dir, name)));
    }
    Ok(metas)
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

pub(super) fn require_file_path(conn: &Connection) -> Result<PathBuf, FerrousDBError> {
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

pub(super) fn ensure_current_recorded(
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
        write_meta(dir, &BranchMeta::new(db_path, &current, None)?)?;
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

    let meta = BranchMeta::new(&db_path, name, Some(current))?;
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
    pass_on_merge_base(&dir, name)?;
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

    // The schema does not have the full-text and the vector indexes.
    let without = |these: &LoadedBranch, others: &LoadedBranch| {
        let indexes = these.special_indexes.clone().into_iter();
        let others = others.special_indexes.clone();
        indexes.filter(move |(name, index)| others.get(name) != Some(index))
    };
    let mut schema_changes: Vec<String> = without(&from_state, &to_state)
        .map(|(name, _)| format!("DROP INDEX {};", sql_name(&name)))
        .collect();
    schema_changes.extend(schema_diff_sql(&from_state.schema, &to_state.schema));
    let made = without(&to_state, &from_state);
    schema_changes.extend(made.map(|(_, (_, sql))| format!("{sql};")));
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

/// The rows of a table by their ids.
pub(super) type RawRows = BTreeMap<i64, Vec<Option<DataType>>>;

pub(crate) struct LoadedBranch {
    pub(super) schema: crate::SchemaSnapshot,
    tables: BTreeMap<String, BTreeMap<i64, Vec<Value>>>,
    pub(super) raw_tables: BTreeMap<String, RawRows>,
    /// The table of each full-text and vector index, which the schema does
    /// not have, and the statement that creates it.
    pub(super) special_indexes: BTreeMap<String, (String, String)>,
    /// All of its schema but for those, without any rows.
    pub(super) empty: FerrousDB,
}

pub(super) fn load_branch_state(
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
pub(super) fn load_file_state(
    live_conn: &Connection,
    path: &Path,
) -> Result<LoadedBranch, FerrousDBError> {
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
        let full_text = catalog.fts_indexes.values().map(|index| {
            let (name, table) = (&index.name, &index.table);
            let on = format!("{} ({})", sql_name(table), sql_name(&index.column));
            let sql = format!("CREATE FULLTEXT INDEX {} ON {on}", sql_name(name));
            (name.clone(), (table.clone(), sql))
        });
        let vector = catalog.vector_indexes.values().map(|index| {
            let (name, table) = (&index.name, &index.table);
            let on = format!("{} ({})", sql_name(table), sql_name(&index.column));
            let metric = index.metric.as_str();
            let sql = format!(
                "CREATE VECTOR INDEX {} ON {on} USING {metric}",
                sql_name(name)
            );
            (name.clone(), (table.clone(), sql))
        });
        Ok(Self {
            schema,
            tables,
            raw_tables,
            special_indexes: full_text.chain(vector).collect(),
            empty: materialize_schema_only(catalog),
        })
    }
}
