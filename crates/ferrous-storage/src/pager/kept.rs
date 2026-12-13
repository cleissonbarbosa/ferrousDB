//! The pages that stay in memory, and the log that stays as long as it was,
//! with several who read and write the same file.

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, Ordering},
};

use super::*;
use crate::{
    page::SlottedPageRef,
    vfs::{FaultInjectVfs, MemoryVfs},
};

const FILE: &str = "kept.ferrous";
const PAGE_SIZE: u16 = 512;

/// The number that each page has, by its place.
type State = BTreeMap<PageId, u32>;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n
    }
}

/// A buffer pool of `pages`, and a log that is full with 20 frames.
fn open<V: Vfs>(vfs: &Arc<V>, pages: usize, sync_mode: SyncMode) -> Arc<Pager<V>> {
    let options = OpenOptions {
        page_size: PAGE_SIZE,
        cache_bytes: pages * PAGE_SIZE as usize,
        wal_autocheckpoint: 20,
        sync_mode,
        ..Default::default()
    };
    Pager::open(Arc::clone(vfs), FILE, options).unwrap()
}

fn put<V: Vfs>(tx: &mut WriteTx<V>, id: PageId, number: u32) -> Result<()> {
    let mut page = SlottedPageMut::init(tx.page_mut(id)?, PageKind::TableLeaf);
    page.insert_cell(0, &number.to_le_bytes())
}

fn number(reader: &impl PageReader, id: PageId) -> u32 {
    let page = reader.read_page(id).unwrap();
    let page = SlottedPageRef::new(&page).unwrap();
    u32::from_le_bytes(page.cell(0).unwrap().try_into().unwrap())
}

fn state<V: Vfs>(view: &ReadView<V>) -> State {
    let pages = 2..view.header().total_pages;
    pages.map(|id| (id, number(view, id))).collect()
}

/// Commits, rollbacks, snapshots that are kept for a while, checkpoints and
/// programs that close and open again, with two of them on the same file.
/// Returns what there was after each commit.
fn run<V: Vfs>(vfs: &Arc<V>, seed: u64, sync_mode: SyncMode) -> Vec<State> {
    let mut rng = Rng(seed);
    let size = |rng: &mut Rng| [4, 12, 200][rng.below(3)];
    let first = size(&mut rng);
    let mut pagers = [Some(open(vfs, first, sync_mode)), None];
    let mut views: Vec<(usize, ReadView<V>, State)> = Vec::new();
    let mut states = vec![State::new()];
    for step in 1..=400u32 {
        let who = rng.below(2);
        let case = format!("seed {seed}, step {step}, {sync_mode:?}");
        let reading = views.iter().any(|(whose, ..)| *whose == who);
        let there = pagers[who].is_some();
        if !there || (!reading && rng.below(12) == 0) {
            let stays_closed = there && pagers[1 - who].is_some();
            drop(pagers[who].take());
            if !stays_closed {
                pagers[who] = Some(open(vfs, size(&mut rng), sync_mode));
            }
        }
        let Some(pager) = &pagers[who] else { continue };
        let now = states.last().unwrap().clone();
        match rng.below(10) {
            kind @ 0..=5 => {
                let mut tx = pager.begin_write().unwrap();
                let mut next = now;
                if next.is_empty() || rng.below(8) == 0 {
                    for _ in 0..=rng.below(4) {
                        let id = tx.allocate_page().unwrap();
                        put(&mut tx, id, step).unwrap();
                        next.insert(id, step);
                    }
                }
                for _ in 0..=rng.below(3) {
                    let id = 2 + rng.below(next.len()) as PageId;
                    assert_eq!(number(&tx, id), next[&id], "{case}");
                    put(&mut tx, id, step).unwrap();
                    next.insert(id, step);
                }
                let counter = tx.change_counter_after_commit().unwrap();
                if kind == 0 {
                    tx.rollback();
                } else {
                    tx.commit().unwrap();
                    let view = pager.begin_read().unwrap();
                    assert_eq!(view.header().change_counter, counter, "{case}");
                    states.push(next);
                }
            }
            6 if views.len() < 3 => views.push((who, pager.begin_read().unwrap(), now)),
            6 | 7 if !views.is_empty() => {
                let (_, view, was) = views.swap_remove(rng.below(views.len()));
                assert_eq!(state(&view), was, "{case}");
            }
            8 if rng.below(3) == 0 => {
                let mode = [CheckpointMode::Passive, CheckpointMode::Truncate][rng.below(2)];
                pager.checkpoint(mode).unwrap();
            }
            _ => {}
        }
        let now = states.last().unwrap();
        for pager in pagers.iter().flatten() {
            assert_eq!(state(&pager.begin_read().unwrap()), *now, "{case}");
        }
        for (_, view, was) in &views {
            if let Some((&id, &then)) = was.iter().next_back() {
                assert_eq!(number(view, id), then, "{case}");
            }
        }
    }
    states
}

/// 12 of them, as the other random tests take theirs.
fn seeds() -> std::ops::Range<u64> {
    let of = |name: &str| std::env::var(name).ok()?.parse::<u64>().ok();
    let first = of("FERROUS_TEST_SEED").unwrap_or(1).max(1);
    first..first + 12 * of("FERROUS_TEST_ROUNDS").unwrap_or(1)
}

#[test]
fn everybody_reads_the_snapshot_they_took() {
    for seed in seeds() {
        for sync_mode in [SyncMode::Full, SyncMode::Normal, SyncMode::Off] {
            // The second one has the locks of Windows.
            for vfs in [MemoryVfs::new(), MemoryVfs::with_mandatory_locks()] {
                let vfs = Arc::new(vfs);
                let states = run(&vfs, seed, sync_mode);
                let pager = open(&vfs, 50, sync_mode);
                let now = state(&pager.begin_read().unwrap());
                assert_eq!(now, *states.last().unwrap(), "seed {seed}");
            }
        }
    }
}

/// The frames of before are after the new ones in the log, or under them.
#[test]
fn the_power_takes_no_commit_that_was_synced_and_no_part_of_another() {
    for seed in seeds() {
        for sync_mode in [SyncMode::Full, SyncMode::Normal] {
            let vfs = Arc::new(FaultInjectVfs::new());
            let states = run(&vfs, seed, sync_mode);
            vfs.power_loss();
            let pager = open(&vfs, 50, sync_mode);
            let now = state(&pager.begin_read().unwrap());
            match sync_mode {
                SyncMode::Full => assert_eq!(now, *states.last().unwrap(), "seed {seed}"),
                _ => assert!(states.contains(&now), "seed {seed}: {now:?}"),
            }
        }
    }
}

/// With the locks and the files of the system, as two programs have them.
#[test]
#[cfg(not(target_arch = "wasm32"))]
fn the_files_of_the_system_do_the_same() {
    let dir = std::env::temp_dir().join(format!("ferrous-kept-{}", std::process::id()));
    for seed in seeds().take(4) {
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let vfs = Arc::new(Within(dir.clone()));
        let states = run(&vfs, seed, SyncMode::Off);
        let pager = open(&vfs, 50, SyncMode::Off);
        let now = state(&pager.begin_read().unwrap());
        assert_eq!(now, *states.last().unwrap(), "seed {seed}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The files of the system, in a directory.
struct Within(std::path::PathBuf);

impl Vfs for Within {
    type File = crate::vfs::OsFile;

    fn open(&self, path: &Path, flags: OpenFlags) -> std::io::Result<Self::File> {
        crate::vfs::OsVfs.open(&self.0.join(path), flags)
    }

    fn exists(&self, path: &Path) -> bool {
        crate::vfs::OsVfs.exists(&self.0.join(path))
    }

    fn delete(&self, path: &Path) -> std::io::Result<()> {
        crate::vfs::OsVfs.delete(&self.0.join(path))
    }

    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        crate::vfs::OsVfs.sync_dir(&self.0.join(path))
    }
}

/// Who writes takes a page out of the buffer pool to change it. Who reads
/// meanwhile has to find it as it was, whole, and all the pages of a snapshot
/// of the same commit.
#[test]
#[cfg(not(target_arch = "wasm32"))]
fn who_reads_while_another_writes_sees_one_commit() {
    let vfs = Arc::new(MemoryVfs::new());
    let pager = open(&vfs, 6, SyncMode::Off);
    let mut tx = pager.begin_write().unwrap();
    for _ in 2..10 {
        let id = tx.allocate_page().unwrap();
        put(&mut tx, id, 0).unwrap();
    }
    tx.commit().unwrap();

    let done = AtomicBool::new(false);
    let look = || {
        let (mut last, mut seen) = (0, 0);
        while !done.load(Ordering::Relaxed) {
            let all = state(&pager.begin_read().unwrap());
            let one = all[&2];
            assert!(all.values().all(|&number| number == one), "{all:?}");
            assert!(one >= last && one.is_multiple_of(2), "{one} after {last}");
            seen += usize::from(one != last);
            last = one;
        }
        seen
    };
    std::thread::scope(|scope| {
        let readers: Vec<_> = (0..3).map(|_| scope.spawn(look)).collect();
        for number in 1..=4000 {
            let mut tx = pager.begin_write().unwrap();
            for id in 2..10 {
                put(&mut tx, id, number).unwrap();
            }
            match number % 2 {
                0 => tx.commit().unwrap(),
                _ => tx.rollback(),
            }
        }
        done.store(true, Ordering::Relaxed);
        let seen: Vec<usize> = readers.into_iter().map(|one| one.join().unwrap()).collect();
        assert!(seen.iter().any(|&one| one > 1), "{seen:?}");
    });
    assert_eq!(number(&pager.begin_read().unwrap(), 9), 4000);
}

/// What a commit writes when it only changes pages where they are: those, and
/// not the header, which says nothing new.
#[test]
fn a_commit_that_changes_nothing_of_the_header_leaves_it_out() {
    let vfs = Arc::new(MemoryVfs::new());
    let pager = open(&vfs, 50, SyncMode::Full);
    let other = open(&vfs, 50, SyncMode::Full);
    let mut tx = pager.begin_write().unwrap();
    let id = tx.allocate_page().unwrap();
    put(&mut tx, id, 1).unwrap();
    tx.commit().unwrap();
    let before = pager.export_wal_frames_since(0).unwrap().len() as u32;
    let counter = other.begin_read().unwrap().header().change_counter;

    let mut tx = pager.begin_write().unwrap();
    put(&mut tx, id, 2).unwrap();
    tx.commit().unwrap();
    let frames = pager.export_wal_frames_since(before).unwrap();
    let pages: Vec<PageId> = frames.iter().map(|frame| frame.page_id).collect();
    assert_eq!(pages, [id]);
    let view = other.begin_read().unwrap();
    assert_eq!(view.header().change_counter, counter);
    assert_eq!(number(&view, id), 2);

    // A replica takes it, and so does who opens the file later.
    let replica = open(&Arc::new(MemoryVfs::new()), 50, SyncMode::Full);
    let all = pager.export_wal_frames_since(0).unwrap();
    replica.apply_wal_frames(&all).unwrap();
    assert_eq!(number(&replica.begin_read().unwrap(), id), 2);
    drop((view, other, pager));
    let again = open(&vfs, 50, SyncMode::Full);
    assert_eq!(number(&again.begin_read().unwrap(), id), 2);

    let mut tx = again.begin_write().unwrap();
    tx.allocate_page().unwrap();
    tx.commit().unwrap();
    let view = again.begin_read().unwrap();
    assert_eq!(view.header().change_counter, counter + 1);
}

/// The log is left as long as it was when it is full, and cut when a program
/// closes it or asks for that. The pages of a commit are not read again.
#[test]
fn a_full_log_starts_over_where_it_is() {
    let vfs = Arc::new(FaultInjectVfs::new());
    let pager = open(&vfs, 50, SyncMode::Normal);
    let log = format!("{FILE}.wal");
    let len = || {
        let file = vfs.open(Path::new(&log), OpenFlags::READ_ONLY).unwrap();
        file.file_size().unwrap()
    };
    let mut tx = pager.begin_write().unwrap();
    let id = tx.allocate_page().unwrap();
    put(&mut tx, id, 0).unwrap();
    tx.commit().unwrap();
    let (mut longest, mut started_over) = (0, 0);
    for now in 1..=200 {
        let mut tx = pager.begin_write().unwrap();
        put(&mut tx, id, now).unwrap();
        tx.commit().unwrap();
        assert!(len() >= longest, "after {now}");
        longest = len();
        started_over += u32::from(!pager.has_uncheckpointed_frames());
        let cached = pager.cached_pages();
        assert_eq!(number(&pager.begin_read().unwrap(), id), now);
        assert_eq!(pager.cached_pages(), cached, "read again after {now}");
    }
    assert!(started_over > 5, "{started_over}");
    pager.checkpoint(CheckpointMode::Truncate).unwrap();
    assert_eq!(len(), 32);
    let mut tx = pager.begin_write().unwrap();
    put(&mut tx, id, 201).unwrap();
    tx.commit().unwrap();
    drop(pager);
    assert_eq!(len(), 32 + 24 + u64::from(PAGE_SIZE));
}
