//! Making a new database, and what a crash may leave of one.
//!
//! A new database is written and not synced, which would take longer than many a
//! first transaction. Until it is committed there is nothing in it to lose, and
//! the first commit has the whole of it in the log
//! ([`Pager::make_base_durable`]). So a crash may take any of its two pages: it is
//! whole if the log has a commit, and else it is made again.

use super::*;
use crate::crypto::is_authentication_failure;

/// The pages of a database with nothing in it: the header, and the catalog.
fn new_database(page_size: u16) -> [Vec<u8>; 2] {
    let mut catalog = vec![0u8; page_size.into()];
    SlottedPageMut::init(&mut catalog, PageKind::TableLeaf).set_short_cells(true);
    stamp_page_checksum(1, &mut catalog);
    [DbHeader::new(page_size).encode(), catalog]
}

pub(super) fn was_committed(header: &DbHeader) -> bool {
    header.change_counter != DbHeader::new(header.page_size).change_counter
}

impl<V: Vfs> Pager<V> {
    /// The size of the pages of the database in `db_file`, which is made if the
    /// file is new, and its log if that had to be opened to know.
    pub(super) fn find_or_make(
        vfs: &V,
        db_path: &Path,
        db_file: &V::File,
        options: &OpenOptions,
        open_wal: impl Fn(usize) -> Result<Arc<Wal<V>>>,
    ) -> Result<(usize, Option<Arc<Wal<V>>>)> {
        let size = db_file.file_size()?;
        let header = match size {
            0..48 => Err(StorageError::NotADatabase),
            _ => {
                let mut probe = [0u8; 48];
                match db_file.read_exact_at(0, &mut probe) {
                    Ok(()) => DbHeader::decode(&probe),
                    Err(err) if is_authentication_failure(&err) => {
                        // A checkpoint writes the page of the header over, and
                        // encrypted it is of use only whole. If that stopped,
                        // the log has the page, as it has that of each commit.
                        // With another key the log does not open either.
                        if let Some(page_size) = wal::page_size_beside(vfs, db_path) {
                            let wal = open_wal(page_size)?;
                            if wal.committed_frames() > 0 {
                                return Ok((page_size, Some(wal)));
                            }
                        }
                        return Err(err.into());
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        };
        // One that was checkpointed is whole in its file, or in its log still.
        let both = |page_size: usize| page_size as u64 * 2;
        if let Ok(header) = &header {
            if was_committed(header) && size >= both(header.page_size.into()) {
                return Ok((header.page_size.into(), None));
            }
        }
        let page_size = match &header {
            Ok(header) => usize::from(header.page_size),
            Err(_) => wal::page_size_beside(vfs, db_path).unwrap_or(options.page_size.into()),
        };
        let both = both(page_size);

        if size == 0 || db_file.lost_bytes_are_zeros() {
            // The two pages that every database has, with zeros for what is
            // missing of them.
            let mut start = vec![0u8; page_size * 2];
            db_file.read_exact_at(0, &mut start[..size.min(both) as usize])?;
            let pages = [&start[..page_size], &start[page_size..]];
            let lost = pages.map(|page| page.iter().all(|&byte| byte == 0));
            if lost[0] || (header.is_ok() && (size < both || lost[1])) {
                let wal = open_wal(page_size)?;
                if wal.committed_frames() > 0 {
                    return Ok((page_size, Some(wal)));
                }
                let made = new_database(page_size as u16);
                let nothing_else =
                    size <= both && (0..2).all(|at| lost[at] || pages[at] == made[at]);
                if nothing_else && !options.read_only {
                    wal.make_db_file(|| {
                        db_file.write_all_at(0, &made[0])?;
                        db_file.write_all_at(page_size as u64, &made[1])?;
                        Ok(())
                    })?;
                    // Only a log synced at each commit makes it durable later.
                    let later =
                        options.sync_mode == SyncMode::Full && db_file.lost_bytes_are_zeros();
                    if options.sync_mode != SyncMode::Off && !later {
                        // Both files are in the directory before the first
                        // sync, so a journaling file system can keep both
                        // entries in the same commit of its journal.
                        db_file.sync_all()?;
                        vfs.sync_dir(db_path)?;
                        wal.mark_dir_synced();
                    }
                    return Ok((page_size, Some(wal)));
                }
            }
        }
        header?;
        if size < both {
            return Err(StorageError::Corrupt(format!(
                "database file truncated ({size} bytes, need at least {both})"
            )));
        }
        Ok((page_size, None))
    }

    /// Makes sure that a commit of `pages` leaves the database whole in its
    /// files if the power fails, when `before` is the header it had.
    ///
    /// The first commit of a new one has the header and every page after the
    /// two first, so it has the whole of it if it has the other one, where the
    /// catalog starts, as it does whenever it makes a table.
    pub(super) fn make_base_durable(
        &self,
        before: &DbHeader,
        pages: &[(PageId, &[u8])],
    ) -> Result<()> {
        let is_new = !was_committed(before) && self.options.sync_mode == SyncMode::Full;
        if is_new && !pages.iter().any(|&(page_id, _)| page_id == 1) {
            self.db_file.sync_all()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        page::SlottedPageRef,
        vfs::{FaultInjectVfs, MemoryVfs},
    };

    const NEW: &str = "new.ferrous";

    fn options(read_only: bool) -> OpenOptions {
        OpenOptions {
            wal_autocheckpoint: 0,
            read_only,
            ..Default::default()
        }
    }

    fn open<V: Vfs>(vfs: &Arc<V>) -> Arc<Pager<V>> {
        Pager::open(Arc::clone(vfs), NEW, options(false)).unwrap()
    }

    /// Commits new pages, each with its number in a cell, and nothing else.
    fn add_pages<V: Vfs>(pager: &Arc<Pager<V>>, count: usize) -> Vec<PageId> {
        let mut tx = pager.begin_write().unwrap();
        let ids: Vec<PageId> = (0..count).map(|_| tx.allocate_page().unwrap()).collect();
        for &id in &ids {
            fill(&mut tx, id);
        }
        tx.commit().unwrap();
        ids
    }

    fn fill<V: Vfs>(tx: &mut WriteTx<V>, id: PageId) {
        let mut page = SlottedPageMut::init(tx.page_mut(id).unwrap(), PageKind::TableLeaf);
        page.insert_cell(0, &id.to_le_bytes()).unwrap();
    }

    /// Reads every page, and so verifies its checksum, and what is in `ids`.
    fn check<V: Vfs>(pager: &Arc<Pager<V>>, ids: &[PageId]) {
        let view = pager.begin_read().unwrap();
        for id in 0..view.header().total_pages {
            view.read_page(id).unwrap();
        }
        for id in ids {
            let page = view.read_page(*id).unwrap();
            let page = SlottedPageRef::new(&page).unwrap();
            assert_eq!(page.cell(0).unwrap(), id.to_le_bytes());
        }
    }

    #[test]
    fn a_new_database_is_not_synced_until_its_first_commit() {
        let vfs = Arc::new(FaultInjectVfs::new());
        let pager = open(&vfs);
        assert_eq!(vfs.total_syncs(), 0);

        // With the power gone there is nothing left of it, and it is new again.
        drop(pager);
        vfs.power_loss();
        assert_eq!(vfs.durable_bytes(Path::new(NEW)).unwrap(), b"");
        let pager = open(&vfs);
        assert_eq!(pager.begin_read().unwrap().header().total_pages, 2);

        // This commit does not have the page of the catalog.
        let ids = add_pages(&pager, 1);
        drop(pager);
        vfs.power_loss();
        check(&open(&vfs), &ids);
    }

    /// The first commit has the page of the catalog, so it syncs the log alone,
    /// and the power goes at each write of the checkpoint that comes after.
    #[test]
    fn a_new_database_is_whole_wherever_its_first_checkpoint_stops() {
        for (writes, torn) in (0..12).flat_map(|at| [(at, 0), (at, 48), (at, 4096)]) {
            let vfs = Arc::new(FaultInjectVfs::new());
            let pager = open(&vfs);
            let mut tx = pager.begin_write().unwrap();
            let mut ids = vec![1];
            ids.extend((0..5).map(|_| tx.allocate_page().unwrap()));
            for &id in &ids {
                fill(&mut tx, id);
            }
            tx.commit().unwrap();
            assert_eq!(vfs.total_syncs(), 1);
            assert_eq!(vfs.durable_bytes(Path::new(NEW)).unwrap(), b"");

            vfs.arm_write_failure(writes, torn);
            let _ = pager.checkpoint(CheckpointMode::Truncate);
            drop(pager);
            vfs.power_loss();
            for read_only in [true, false] {
                match Pager::open(Arc::clone(&vfs), NEW, options(read_only)) {
                    Ok(pager) => check(&pager, &ids),
                    Err(err) => panic!("after {writes} writes and {torn} bytes: {err}"),
                }
            }
        }
    }

    /// A crash keeps either page of a new file, or none, or part of the file.
    #[test]
    fn a_database_that_was_being_made_is_made_again() {
        let [header, catalog] = new_database(4096);
        let zeros = vec![0u8; 4096];
        for left in [
            vec![],
            zeros.clone(),
            [&zeros[..], &zeros].concat(),
            header.clone(),
            header[..512].to_vec(),
            [&header[..], &zeros].concat(),
            [&zeros[..], &catalog].concat(),
            [&header[..], &catalog[..512]].concat(),
        ] {
            let vfs = Arc::new(MemoryVfs::new());
            vfs.seed_bytes(NEW, left);
            let pager = open(&vfs);
            let ids = add_pages(&pager, 3);
            check(&pager, &ids);
            pager.checkpoint(CheckpointMode::Truncate).unwrap();
            drop(pager);
            check(&open(&vfs), &ids);
        }
    }

    /// Nothing that may be of somebody is taken for a new database.
    #[test]
    fn a_file_with_anything_else_in_it_is_refused_and_not_written() {
        let [header, catalog] = new_database(4096);
        let zeros = vec![0u8; 4096];
        let mut damaged = header.clone();
        damaged[20] ^= 1;
        let mut other = catalog.clone();
        other[200] = 1;
        let refused = |file: Vec<u8>, read_only| {
            let vfs = Arc::new(MemoryVfs::new());
            vfs.seed_bytes(NEW, file.clone());
            assert!(Pager::open(Arc::clone(&vfs), NEW, options(read_only)).is_err());
            assert_eq!(vfs.snapshot_bytes(Path::new(NEW)).unwrap(), file);
        };
        for file in [
            b"hello".to_vec(),
            vec![0u8; 3 * 4096],
            [&zeros[..], &other].concat(),
            [&damaged[..], &catalog].concat(),
            [&damaged[..], &zeros].concat(),
            [&zeros[..], &catalog, &catalog].concat(),
        ] {
            refused(file, false);
        }
        // Nor does who only reads make one.
        refused(vec![], true);
        refused(zeros, true);
    }

    #[test]
    fn a_new_replica_is_whole_after_the_first_frames_it_is_given() {
        let source = open(&Arc::new(MemoryVfs::new()));
        let ids = add_pages(&source, 2);
        let frames = source.export_wal_frames_since(0).unwrap();

        let vfs = Arc::new(FaultInjectVfs::new());
        let replica = open(&vfs);
        replica.apply_wal_frames(&frames).unwrap();
        drop(replica);
        vfs.power_loss();
        check(&open(&vfs), &ids);
    }
}
