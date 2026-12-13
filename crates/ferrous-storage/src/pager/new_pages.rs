//! The commit of a transaction that adds many pages, such as one that loads
//! data.
//!
//! A commit that fills the log is in it only for a moment: the checkpoint that
//! follows copies it to the database file, and the log starts over. So its new
//! pages, which are past the end of the database, go straight to their place,
//! and the log has only what changed of the pages that were there before. Until
//! the log has the commit, the header says that the database ends before them,
//! and nobody looks there.

use super::*;

/// How many new pages make writing them once worth one more sync.
const WORTH_A_SYNC: usize = 256;

/// The pages are written this many at a time.
const AT_ONCE: usize = 64;

impl<V: Vfs> Pager<V> {
    /// Commits `pages`, which are in order and have the header after them all,
    /// in a database that had `end` pages and the header `before`, and
    /// checkpoints it. `None`, with nothing done, if it is better done in the
    /// log alone.
    pub(super) fn commit_new_pages(
        &self,
        before: &DbHeader,
        end: PageId,
        pages: &[(PageId, &[u8])],
        total_pages: u32,
    ) -> Result<Option<CheckpointStats>> {
        let threshold = self.options.wal_autocheckpoint as usize;
        let frames = self.wal.committed_frames() as usize + pages.len();
        let (body, header) = pages.split_at(pages.len() - 1);
        let (old, new) = body.split_at(body.partition_point(|&(page_id, _)| page_id < end));
        if threshold == 0 || frames < threshold || new.len() < WORTH_A_SYNC {
            return Ok(None);
        }
        let synced = self.options.sync_mode != SyncMode::Off;
        self.wal
            .commit_alone(&self.db_file, &[old, header].concat(), total_pages, || {
                // A crash is told from a file that is not a database only if
                // there is nothing after the first pages of a new one, so
                // those are there before the others are.
                if synced && !creation::was_committed(before) {
                    self.db_file.sync_all()?;
                }
                self.put(new)?;
                if synced {
                    self.db_file.sync_all()?;
                }
                Ok(())
            })?
            .transpose()
    }

    /// Writes pages, which are in order, in their place in the database file.
    fn put(&self, mut pages: &[(PageId, &[u8])]) -> Result<()> {
        let mut together = Vec::with_capacity(pages.len().min(AT_ONCE) * self.page_size);
        while let Some(&(first, _)) = pages.first() {
            together.clear();
            let mut run = 0;
            for &(page_id, page) in pages.iter().take(AT_ONCE) {
                if page_id - first != run as u32 {
                    break;
                }
                together.extend_from_slice(page);
                run += 1;
            }
            let offset = u64::from(first) * self.page_size as u64;
            self.db_file.write_all_at(offset, &together)?;
            pages = &pages[run..];
        }
        Ok(())
    }
}

/// Checks that a commit of `pages` that a replica is given, which takes it from
/// `end` pages to `total_pages`, has all the new ones: the log does not have
/// those of a commit made as above.
pub(super) fn all_there(pages: &[(PageId, &[u8])], end: u32, total_pages: u32) -> Result<()> {
    let mut given: Vec<PageId> = pages.iter().map(|&(page_id, _)| page_id).collect();
    given.sort_unstable();
    match (end..total_pages).find(|page_id| given.binary_search(page_id).is_err()) {
        None => Ok(()),
        Some(page_id) => Err(StorageError::Corrupt(format!(
            "a replicated commit adds page {page_id} and does not have it"
        ))),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{
        page::SlottedPageRef,
        vfs::{FaultInjectVfs, MemoryVfs},
    };

    const FILE: &str = "pages.ferrous";
    const MANY: u32 = 300;
    const PAGE_SIZE: usize = 512;

    fn open<V: Vfs>(vfs: &Arc<V>, wal_autocheckpoint: u32) -> Arc<Pager<V>> {
        let options = OpenOptions {
            wal_autocheckpoint,
            page_size: PAGE_SIZE as _,
            ..Default::default()
        };
        Pager::open(Arc::clone(vfs), FILE, options).unwrap()
    }

    /// Adds `count` pages, and writes `mark` in them and in the ones there were.
    pub(in super::super) fn write<V: Vfs>(
        pager: &Arc<Pager<V>>,
        count: u32,
        mark: u8,
    ) -> Result<()> {
        let mut tx = pager.begin_write()?;
        for _ in 0..count {
            tx.allocate_page()?;
        }
        for id in 1..tx.header().total_pages {
            let mut page = SlottedPageMut::init(tx.page_mut(id)?, PageKind::TableLeaf);
            page.insert_cell(0, &[mark; 9])?;
        }
        tx.commit()
    }

    /// The pages of the database and the mark that is in all of them.
    pub(in super::super) fn read<V: Vfs>(pager: &Arc<Pager<V>>) -> (u32, u8) {
        let view = pager.begin_read().unwrap();
        let pages = view.header().total_pages;
        let mark = |id| {
            let page = view.read_page(id).unwrap();
            let page = SlottedPageRef::new(&page).unwrap();
            match page.cell_count() {
                0 => 0,
                _ => page.cell(0).unwrap()[0],
            }
        };
        let first = mark(1);
        assert!((2..pages).all(|id| mark(id) == first));
        (pages, first)
    }

    #[test]
    fn a_large_commit_is_whole_or_not_there_wherever_it_stops() {
        // A new database, one that was checkpointed, and one with a commit in
        // the log alone.
        for earlier in [None, Some(true), Some(false)] {
            let start = || {
                let vfs = Arc::new(FaultInjectVfs::new());
                let pager = open(&vfs, MANY);
                if let Some(checkpointed) = earlier {
                    write(&pager, 3, 1).unwrap();
                    if checkpointed {
                        pager.checkpoint(CheckpointMode::Truncate).unwrap();
                    }
                }
                (vfs, pager)
            };
            let (vfs, pager) = start();
            let was = read(&pager);
            let writes = vfs.total_writes();
            write(&pager, MANY, 2).unwrap();
            let writes = vfs.total_writes() - writes;
            assert_eq!(read(&pager), (was.0 + MANY, 2));
            assert!(!pager.has_uncheckpointed_frames());
            let file = vfs.durable_bytes(Path::new(FILE)).unwrap();
            assert_eq!(file.len(), (was.0 + MANY) as usize * PAGE_SIZE);

            let mut seen = [0, 0];
            for (at, torn) in (0..=writes).flat_map(|at| [(at, 0), (at, 600), (at, 5000)]) {
                for power_goes in [true, false] {
                    let (vfs, pager) = start();
                    vfs.arm_write_failure(at, torn);
                    let done = write(&pager, MANY, 2);
                    assert_eq!(done.is_ok(), at == writes);
                    vfs.disarm();
                    drop(pager);
                    if power_goes {
                        vfs.power_loss();
                    }
                    let pager = open(&vfs, MANY);
                    let now = read(&pager);
                    let made = now == (was.0 + MANY, 2);
                    assert!(made || (now == was && done.is_err()), "{at} {torn} {now:?}");
                    seen[usize::from(made)] += 1;
                    // What was left after the end is not in the way.
                    write(&pager, MANY, 3).unwrap();
                    drop(pager);
                    vfs.power_loss();
                    assert_eq!(read(&open(&vfs, MANY)), (now.0 + MANY, 3));
                }
            }
            assert!(seen[0] > 0 && seen[1] > 6, "{seen:?}");
        }
    }

    #[test]
    fn who_is_reading_keeps_what_was_there() {
        let vfs = Arc::new(FaultInjectVfs::new());
        let pager = open(&vfs, MANY);
        write(&pager, 3, 1).unwrap();
        let view = pager.begin_read().unwrap();
        write(&pager, MANY, 2).unwrap();
        // The log has it all, as the pages that are read are to be kept.
        let frames = pager.export_wal_frames_since(0).unwrap();
        assert!(frames.len() > MANY as usize);
        assert_eq!(view.header().total_pages, 5);
        let page = view.read_page(4).unwrap();
        let page = SlottedPageRef::new(&page).unwrap();
        assert_eq!(page.cell(0).unwrap(), [1; 9]);
        assert_eq!(read(&pager), (5 + MANY, 2));
        drop(view);
        drop(pager);
        vfs.power_loss();
        assert_eq!(read(&open(&vfs, MANY)), (5 + MANY, 2));
    }

    /// The log of a commit that was not checkpointed to the end does not have
    /// its new pages.
    #[test]
    fn a_replica_refuses_a_commit_without_its_new_pages() {
        let vfs = Arc::new(FaultInjectVfs::new());
        let pager = open(&vfs, MANY);
        write(&pager, 3, 1).unwrap();
        let first = pager.export_wal_frames_since(0).unwrap();
        // The log goes in one write, after the new pages.
        vfs.arm_write_failure(u64::from(MANY.div_ceil(AT_ONCE as u32)) + 1, 0);
        assert!(write(&pager, MANY, 2).is_err());
        vfs.disarm();
        assert_eq!(read(&pager), (5 + MANY, 2));
        let frames = pager.export_wal_frames_since(0).unwrap();
        assert!(frames.len() > first.len());

        let replica = open(&Arc::new(MemoryVfs::new()), 0);
        replica.apply_wal_frames(&first).unwrap();
        let rest = &frames[first.len()..];
        let refused = replica.apply_wal_frames(rest).unwrap_err().to_string();
        assert!(refused.contains("adds page 5"), "{refused}");
        assert_eq!(read(&replica), (5, 1));
    }
}
