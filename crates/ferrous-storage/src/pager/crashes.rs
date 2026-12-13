//! What writes over the database file, stopped at each of its writes.

use super::{
    new_pages::tests::{read, write},
    *,
};
use crate::{
    crypto::EncryptedVfs,
    vfs::{FaultInjectVfs, MemoryVfs},
};

const FILE: &str = "crash.ferrous";

/// The pages of a database, and the mark that is in all of them.
type State = (u32, u8);

/// What the files have after it stops.
#[derive(Debug, Clone, Copy)]
enum Left {
    /// All that was written: only the program stopped.
    Everything,
    /// What was synced: the power went.
    Synced,
    /// That, and so many bytes more of the database file, as the disk may write
    /// one file before the other.
    SyncedAnd(usize),
}

/// How much the disk has of the write that fails, and what is left. What it has
/// of that write it keeps in any case.
const STOPS: [(u64, Left); 9] = [
    (0, Left::Everything),
    (600, Left::Everything),
    (5000, Left::Everything),
    (0, Left::Synced),
    (600, Left::Synced),
    (5000, Left::Synced),
    (0, Left::SyncedAnd(512)),
    (0, Left::SyncedAnd(6000)),
    (0, Left::SyncedAnd(1 << 30)),
];

type Run<V> = dyn Fn(&Arc<Pager<V>>) -> Result<()>;

/// A change that has to be whole or not there.
struct Change<V: Vfs> {
    name: &'static str,
    run: Box<Run<V>>,
    /// What there is after it, if it is not what there was.
    to: Option<State>,
    /// Whether nothing of it is lost once it returns, as a commit may be that
    /// was not synced.
    syncs: bool,
}

fn open<V: Vfs>(vfs: &Arc<V>, page_size: u16, sync_mode: SyncMode) -> Arc<Pager<V>> {
    let options = OpenOptions {
        wal_autocheckpoint: 280,
        page_size,
        sync_mode,
        ..Default::default()
    };
    Pager::open(Arc::clone(vfs), FILE, options).unwrap()
}

/// Runs `change` on a database that has `first` pages with 1 in its file, and
/// with 2 in its log alone if `in_the_log`, and stops it everywhere.
fn stop_everywhere<V: Vfs>(
    over: impl Fn(Arc<FaultInjectVfs>) -> V,
    sync_modes: &[SyncMode],
    (page_size, first, in_the_log): (u16, u32, bool),
    change: &Change<V>,
) {
    for &sync_mode in sync_modes {
        let start = || {
            let faults = Arc::new(FaultInjectVfs::new());
            let vfs = Arc::new(over(Arc::clone(&faults)));
            let pager = open(&vfs, page_size, sync_mode);
            write(&pager, first - 2, 1).unwrap();
            pager.checkpoint(CheckpointMode::Truncate).unwrap();
            if in_the_log {
                write(&pager, 0, 2).unwrap();
            }
            (faults, vfs, pager)
        };
        let (faults, _, pager) = start();
        let was = read(&pager);
        let to = change.to.unwrap_or(was);
        let writes = faults.total_writes();
        (change.run)(&pager).unwrap();
        let writes = faults.total_writes() - writes;
        assert_eq!(read(&pager), to, "{}", change.name);

        let mut seen = [0, 0];
        for at in 0..=writes {
            for (torn, left) in STOPS {
                let case = format!(
                    "{} {page_size} {sync_mode:?} {at}/{writes} {torn} {left:?}",
                    change.name
                );
                let (faults, vfs, pager) = start();
                faults.arm_write_failure(at, torn);
                let done = (change.run)(&pager);
                faults.disarm();
                drop(pager);
                match left {
                    Left::Everything => {}
                    Left::Synced => faults.power_loss(),
                    Left::SyncedAnd(more) => {
                        faults.power_loss_with_torn_tail(Path::new(FILE), more);
                    }
                }
                let now = look(&vfs, page_size, sync_mode, &case);
                // Without a sync at each commit the power takes the last ones,
                // but not a part of them.
                let loses = sync_mode == SyncMode::Normal && !matches!(left, Left::Everything);
                let old = now == was || (loses && now == (first, 1));
                assert!(now == to || old, "{case}: {now:?}");
                if done.is_ok() && (change.syncs || !loses) {
                    assert_eq!(now, to, "{case}");
                }
                seen[usize::from(now == to)] += 1;

                // It goes on as any other, and what it was before is not in its
                // way, nor left in its file.
                let pager = open(&vfs, page_size, sync_mode);
                write(&pager, 3, 7).unwrap();
                pager.checkpoint(CheckpointMode::Truncate).unwrap();
                drop(pager);
                faults.power_loss();
                let pager = open(&vfs, page_size, sync_mode);
                assert_eq!(read(&pager), (now.0 + 3, 7), "{case}");
                let size = pager.db_file.file_size().unwrap();
                assert_eq!(size, u64::from(now.0 + 3) * u64::from(page_size), "{case}");
            }
        }
        assert!(seen[1] > 0 && (was == to || seen[0] > 0), "{seen:?}");
    }
}

/// Opens what was left, and reads every page of it.
fn look<V: Vfs>(vfs: &Arc<V>, page_size: u16, sync_mode: SyncMode, case: &str) -> State {
    let read = std::panic::AssertUnwindSafe(|| read(&open(vfs, page_size, sync_mode)));
    std::panic::catch_unwind(read).unwrap_or_else(|_| panic!("{case}: damaged"))
}

fn plain(faults: Arc<FaultInjectVfs>) -> FaultInjectVfs {
    FaultInjectVfs::clone(&faults)
}

fn encrypted(faults: Arc<FaultInjectVfs>) -> EncryptedVfs<FaultInjectVfs> {
    EncryptedVfs::new(faults, [0x42; 32])
}

const BOTH: &[SyncMode] = &[SyncMode::Full, SyncMode::Normal];

fn checkpoint<V: Vfs>(mode: CheckpointMode) -> Change<V> {
    Change {
        name: "checkpoint",
        run: Box::new(move |pager| pager.checkpoint(mode).map(|_| ())),
        to: None,
        syncs: true,
    }
}

/// The log is on the disk before the pages of the database are written over.
#[test]
fn a_checkpoint_that_stops_damages_no_page() {
    for mode in [CheckpointMode::Truncate, CheckpointMode::Passive] {
        stop_everywhere(plain, BOTH, (512, 40, true), &checkpoint(mode));
    }
}

#[test]
fn a_checkpoint_of_an_encrypted_database_that_stops_damages_no_page() {
    let truncate = checkpoint(CheckpointMode::Truncate);
    stop_everywhere(encrypted, BOTH, (4096, 3, true), &truncate);
}

fn commit<V: Vfs>(count: u32, to: u32) -> Change<V> {
    Change {
        name: "commit",
        run: Box::new(move |pager| write(pager, count, 3)),
        to: Some((to, 3)),
        syncs: false,
    }
}

/// The same where a commit fills the log, and where it adds many pages.
#[test]
fn a_commit_that_checkpoints_is_whole_or_not_there() {
    let normal = &[SyncMode::Normal];
    stop_everywhere(plain, BOTH, (512, 150, true), &commit(0, 150));
    stop_everywhere(plain, normal, (512, 20, false), &commit(300, 320));
    stop_everywhere(plain, normal, (512, 20, true), &commit(300, 320));
}

/// After a checkpoint the next commit is written over its frames. The disk may
/// write the end of that commit before its start, and before the new header or
/// the new length of the log, and the power go between the two. The frames at
/// the start, which are whole, are not to be read again: the database file has
/// had newer pages since.
#[test]
fn the_frames_of_before_a_checkpoint_do_not_come_back() {
    for &sync_mode in BOTH {
        for mode in [CheckpointMode::Truncate, CheckpointMode::Passive] {
            for opened_again in [false, true] {
                let faults = Arc::new(FaultInjectVfs::new());
                let mut pager = open(&faults, 512, sync_mode);
                write(&pager, 10, 1).unwrap();
                let first = pager.wal.committed_frames() as usize * (24 + 512) + 32;
                write(&pager, 0, 2).unwrap();
                let stats = pager.checkpoint(mode).unwrap();
                assert!(stats.truncated, "{stats:?}");
                if opened_again {
                    drop(pager);
                    pager = open(&faults, 512, sync_mode);
                }

                // What the disk has for sure when the first frame is written:
                // the write of the header is the one before it.
                let on_disk = |name| faults.durable_bytes(Path::new(name)).unwrap();
                let log = format!("{FILE}.wal");
                faults.arm_write_failure(1, 0);
                write(&pager, 30, 3).unwrap_err();
                faults.disarm();
                let file = on_disk(FILE);
                let mut start = on_disk(&log);
                start.resize(first, 0);
                write(&pager, 30, 3).unwrap();
                let written = faults.open(Path::new(&log), OpenFlags::READ_ONLY).unwrap();
                written.sync_all().unwrap();
                let end = on_disk(&log);

                let left = Arc::new(MemoryVfs::new());
                left.seed_bytes(FILE, file);
                left.seed_bytes(log, [&start, &end[first..]].concat());
                let now = read(&open(&left, 512, sync_mode));
                assert_eq!(now, (12, 2), "{sync_mode:?} {mode:?} {opened_again}");
            }
        }
    }
}

/// Who commits may not have synced what it did, and another may have the same
/// database open next, or be told to sync each commit.
#[test]
fn the_commits_that_are_found_in_the_log_are_synced_before_a_checkpoint() {
    for torn in [0, 600, 5000] {
        let faults = Arc::new(FaultInjectVfs::new());
        let pager = open(&faults, 512, SyncMode::Normal);
        write(&pager, 30, 1).unwrap();
        pager.checkpoint(CheckpointMode::Truncate).unwrap();
        write(&pager, 0, 2).unwrap();
        drop(pager);

        let pager = open(&faults, 512, SyncMode::Full);
        faults.arm_write_failure(1, torn);
        pager.checkpoint(CheckpointMode::Truncate).unwrap_err();
        drop(pager);
        faults.power_loss();
        assert_eq!(read(&open(&faults, 512, SyncMode::Full)), (32, 2));
    }
}
