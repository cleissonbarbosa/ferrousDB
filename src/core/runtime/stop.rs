//! Ending a statement before it is done: because it has run for longer than its
//! connection lets one ([`ExecutionLimits::timeout_ms`]), or because somebody
//! asked for it ([`InterruptHandle`]).
//!
//! What reads a page, writes a row or joins two calls [`tick`], which looks at
//! the clock and at what was asked once in [`EVERY`] calls, and costs next to
//! nothing in the others. Once it has said that the statement has to stop, it
//! says so until the statement ends: what goes on another way after an error
//! does not go on after this one.
//!
//! A statement that is stopped fails, and is undone as any other that does.
//! [`finish_change`] is the last moment for it: a change that has begun to be
//! kept is kept whole.
//!
//! [`ExecutionLimits::timeout_ms`]: crate::ExecutionLimits::timeout_ms

use std::{
    cell::{Cell, RefCell},
    cmp::Ordering,
    sync::{
        atomic::{self, AtomicU64},
        Arc,
    },
};

use ferrous_storage::StorageError;

use crate::core::{clock::Steady, error_handling::FerrousDBError};

/// How many calls of [`tick`] there are for one that looks. What is done
/// between two calls takes some microseconds at most.
const EVERY: u32 = 64;

/// How many keys are given at once to what only stops between two calls.
const AT_ONCE: usize = 4096;

thread_local! {
    /// How many calls of [`tick`] are left before one looks.
    static LEFT: Cell<u32> = const { Cell::new(u32::MAX) };
    /// What the statement that this thread is running stops for, if there is
    /// anything.
    static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
}

/// Stops the statement that a [`Connection`](crate::Connection) is running,
/// from another thread: see
/// [`Connection::interrupt_handle`](crate::Connection::interrupt_handle).
#[derive(Debug, Clone, Default)]
pub struct InterruptHandle {
    /// How many times it was asked. A statement stops for what is asked after
    /// it starts, and not for what was asked before.
    asked: Arc<AtomicU64>,
}

impl InterruptHandle {
    /// Asks the statement that is running to stop. It fails with
    /// [`FerrousDBError::Interrupted`] and changes nothing, unless it ends
    /// before it finds out. Does nothing if none is running: the next one is
    /// not stopped.
    pub fn interrupt(&self) {
        self.asked.fetch_add(1, atomic::Ordering::Relaxed);
    }

    fn times(&self) -> u64 {
        self.asked.load(atomic::Ordering::Relaxed)
    }

    /// Whether there is another one than this, which is the only one that can
    /// be used if there is not.
    fn is_shared(&self) -> bool {
        Arc::strong_count(&self.asked) > 1
    }
}

/// What a statement stops for.
#[derive(Clone)]
pub(crate) struct Watch {
    /// When it started, and for how many milliseconds it may run.
    time: Option<(Option<Steady>, u64)>,
    /// Who can ask it to stop, and how many times they had when it started.
    handle: Option<(InterruptHandle, u64)>,
    stopped: Option<Reason>,
    /// Whether it is changing the database, in which what it runs inside
    /// takes part.
    changing: bool,
    /// Whether its change is kept, after which it does not stop.
    kept: bool,
    /// How many times a test lets it look before it has to stop.
    #[cfg(test)]
    looks: Option<u32>,
}

#[derive(Clone, Copy)]
enum Reason {
    Time(u64),
    Asked,
}

impl Watch {
    fn has_to_stop(&mut self) -> bool {
        if self.kept {
            return false;
        }
        #[cfg(test)]
        if let Some(looks) = &mut self.looks {
            match looks.checked_sub(1) {
                Some(left) => *looks = left,
                None => self.stopped = Some(Reason::Asked),
            }
        }
        if self.stopped.is_none() {
            let is_asked = |(handle, before): &(InterruptHandle, u64)| handle.times() != *before;
            // Without a clock there is no telling that it has time left.
            let is_late = |(start, most): &(Option<Steady>, u64)| {
                start.is_none_or(|start| start.elapsed_ms() >= *most)
            };
            if self.handle.as_ref().is_some_and(is_asked) {
                self.stopped = Some(Reason::Asked);
            } else if self.time.as_ref().is_some_and(is_late) {
                self.stopped = self.time.map(|(_, most)| Reason::Time(most));
            }
        }
        self.stopped.is_some()
    }
}

/// The statement has to stop. Why is told when it becomes an error of the
/// engine.
#[derive(Debug)]
pub(crate) struct Stopped;

impl From<Stopped> for FerrousDBError {
    fn from(_: Stopped) -> Self {
        why()
    }
}

impl From<Stopped> for StorageError {
    fn from(_: Stopped) -> Self {
        StorageError::Interrupted
    }
}

/// The error of the statement that was stopped.
pub(crate) fn why() -> FerrousDBError {
    let reason = WATCH.with_borrow(|watch| watch.as_ref().and_then(|watch| watch.stopped));
    match reason {
        Some(Reason::Time(most)) => FerrousDBError::LimitExceeded(format!(
            "the statement ran for longer than timeout_ms ({most})"
        )),
        Some(Reason::Asked) | None => FerrousDBError::Interrupted,
    }
}

/// A statement that is running. Once it is dropped nothing stops this thread.
#[must_use]
pub(crate) struct Running {
    /// Whether it is not part of another one.
    outermost: bool,
}

/// Starts a statement that may run for `timeout_ms` and that `handle` stops,
/// or a part of the one that is running, which has the time of the whole.
pub(crate) fn start(timeout_ms: Option<u64>, handle: &InterruptHandle) -> Running {
    if timeout_ms.is_none() && !handle.is_shared() {
        return Running { outermost: false };
    }
    go_on(Some(Watch {
        time: timeout_ms.map(|most| (Steady::now(), most)),
        handle: handle.is_shared().then(|| (handle.clone(), handle.times())),
        stopped: None,
        changing: false,
        kept: false,
        #[cfg(test)]
        looks: None,
    }))
}

/// What the statement that this thread is running stops for, for the part of
/// it that runs in another thread, which [`go_on`]s with it.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn watch() -> Option<Watch> {
    WATCH.with_borrow(Clone::clone)
}

pub(crate) fn go_on(with: Option<Watch>) -> Running {
    let outermost = WATCH.with_borrow_mut(|watch| {
        let is_new = watch.is_none() && with.is_some();
        if is_new {
            *watch = with;
        }
        is_new
    });
    if outermost {
        LEFT.set(0);
    }
    Running { outermost }
}

impl Running {
    /// Check once more before returning a result. A single scalar can take
    /// longer than the whole deadline after the last tick. A change already
    /// kept by `finish_change` cannot be interrupted here.
    pub(crate) fn ended<T>(self, result: Result<T, FerrousDBError>) -> Result<T, FerrousDBError> {
        if self.outermost {
            let stopped = WATCH.with_borrow_mut(|watch| {
                watch.as_mut().is_some_and(|one| {
                    one.stopped.is_some() || (result.is_ok() && one.has_to_stop())
                })
            });
            if stopped {
                return Err(why());
            }
        }
        result
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.outermost {
            WATCH.set(None);
            LEFT.set(u32::MAX);
        }
    }
}

/// Fails if the statement has to stop, which it looks at now and then.
#[inline]
pub(crate) fn tick() -> Result<(), Stopped> {
    let left = LEFT.get();
    if left > 0 {
        LEFT.set(left - 1);
        return Ok(());
    }
    look()
}

#[cold]
fn look() -> Result<(), Stopped> {
    let checked = check();
    LEFT.set(match (&checked, is_watched()) {
        #[cfg(test)]
        (Ok(()), true)
            if WATCH.with_borrow(|one| one.as_ref().is_some_and(|w| w.looks.is_some())) =>
        {
            0
        }
        (Ok(()), true) => EVERY,
        (Ok(()), false) => u32::MAX,
        (Err(_), _) => 0,
    });
    checked
}

/// Fails if the statement has to stop now.
pub(crate) fn check() -> Result<(), Stopped> {
    let has_to = |watch: &mut Option<Watch>| watch.as_mut().is_some_and(Watch::has_to_stop);
    match WATCH.with_borrow_mut(has_to) {
        true => {
            LEFT.set(0);
            Err(Stopped)
        }
        false => Ok(()),
    }
}

/// Whether anything can stop the statement.
pub(crate) fn is_watched() -> bool {
    WATCH.with_borrow(Option::is_some)
}

/// `all`, in parts after each of which the statement can stop.
pub(crate) fn parts<T>(all: &[T]) -> std::slice::Chunks<'_, T> {
    all.chunks(match is_watched() {
        true => AT_ONCE,
        false => all.len().max(1),
    })
}

/// A change of the database that is being made.
#[must_use]
pub(crate) struct Change {
    /// Whether it is part of a change of the same statement, such as what a
    /// trigger does.
    is_part: bool,
}

pub(crate) fn start_change() -> Change {
    let begin = |watch: &mut Watch| std::mem::replace(&mut watch.changing, true);
    let is_part = WATCH.with_borrow_mut(|watch| watch.as_mut().is_some_and(begin));
    Change { is_part }
}

/// Ends a change that was made whole, before it is kept: the last moment for
/// the statement to stop, in which case the change has to be undone.
pub(crate) fn finish_change(change: &Change) -> Result<(), Stopped> {
    if !change.is_part {
        check()?;
        keep();
    }
    Ok(())
}

/// Says that the change of the statement is being kept, so that nothing
/// stops it.
pub(crate) fn keep() {
    WATCH.with_borrow_mut(|watch| {
        if let Some(watch) = watch {
            watch.kept = true;
        }
    });
}

impl Drop for Change {
    fn drop(&mut self) {
        if !self.is_part {
            WATCH.with_borrow_mut(|watch| {
                if let Some(watch) = watch {
                    watch.changing = false;
                }
            });
        }
    }
}

/// Sorts `items` as [`slice::sort_by`] does, which has no way to stop but to
/// unwind, so that it stops when the statement has to.
pub(crate) fn sort_by<T>(
    items: &mut [T],
    mut compare: impl FnMut(&T, &T) -> Ordering,
) -> Result<(), Stopped> {
    #[cfg(panic = "unwind")]
    if is_watched() {
        use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
        // What is left of `items` is some order of them, and is not used.
        let sorted = catch_unwind(AssertUnwindSafe(|| {
            items.sort_by(|one, other| match tick() {
                Ok(()) => compare(one, other),
                // Not a panic that anybody is told of.
                Err(stopped) => resume_unwind(Box::new(stopped)),
            });
        }));
        return sorted.map_err(|cause| match cause.downcast::<Stopped>() {
            Ok(stopped) => *stopped,
            Err(cause) => resume_unwind(cause),
        });
    }
    items.sort_by(&mut compare);
    Ok(())
}

/// Runs a statement that has to stop once it has looked `looks` times, which
/// it then does at every chance.
#[cfg(test)]
pub(crate) fn stopped_after<T>(
    looks: u32,
    run: impl FnOnce() -> Result<T, FerrousDBError>,
) -> Result<T, FerrousDBError> {
    let running = go_on(Some(Watch {
        time: None,
        handle: None,
        stopped: None,
        changing: false,
        kept: false,
        looks: Some(looks),
    }));
    running.ended(run())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Connection, Database, ResultSet};

    const SETUP: &[&str] = &[
        "CREATE TABLE parents (id INTEGER PRIMARY KEY, n INTEGER UNIQUE, t TEXT, CHECK (n < 1000))",
        "CREATE TABLE children (id INTEGER PRIMARY KEY,
            parent INTEGER REFERENCES parents (id) ON DELETE CASCADE, v REAL)",
        "CREATE TABLE log (what TEXT, n INTEGER)",
        "CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT, place VECTOR(2))",
        "CREATE INDEX by_v ON children (v)",
        "CREATE VIEW sums AS SELECT parent, SUM(v) AS total FROM children GROUP BY parent",
        "CREATE TRIGGER told AFTER UPDATE ON parents BEGIN
            INSERT INTO log VALUES ('updated', NEW.n);
            UPDATE children SET v = v + 1 WHERE parent = NEW.id;
         END",
    ];

    fn database() -> Connection {
        let mut conn = Database::in_memory().connect();
        for sql in SETUP {
            conn.execute(sql).unwrap();
        }
        for n in 1..=12 {
            let ten = n * 10;
            let of = 1 + n % 5;
            for sql in [
                format!("INSERT INTO parents VALUES ({n}, {ten}, 'p{n}')"),
                format!("INSERT INTO docs VALUES ({n}, 'word{n} and more', VEC('[{n}.0, 1.0]'))"),
            ] {
                conn.execute(&sql).unwrap();
            }
            if n > 5 {
                let sql = format!("INSERT INTO children VALUES ({n}, {of}, {n}.5)");
                conn.execute(&sql).unwrap();
            }
        }
        conn
    }

    /// All there is in a database, but for how its pages are laid out.
    fn contents(conn: &Connection) -> (crate::SchemaSnapshot, Vec<ResultSet>) {
        let all = |table: &str| conn.query(&format!("SELECT * FROM {table}")).unwrap();
        let schema = conn.schema_snapshot().unwrap();
        let mut names: Vec<&String> = schema.tables.keys().collect();
        names.sort();
        let rows = names.into_iter().map(|name| all(name)).collect();
        (schema, rows)
    }

    /// Stops `sql` at every moment that it can be, until it is not any more.
    /// Gives in how many it was.
    fn stop_everywhere(sql: &str, in_transaction: bool) -> u32 {
        let mut conn = database();
        if in_transaction {
            conn.execute("BEGIN").unwrap();
            conn.execute("INSERT INTO log VALUES ('before', 0)")
                .unwrap();
        }
        let before = contents(&conn);
        for looks in 0.. {
            let ran = stopped_after(looks, || conn.execute(sql));
            assert_eq!(conn.in_transaction(), in_transaction, "{sql}, at {looks}");
            match ran {
                Ok(_) => {
                    let expected = database().execute(sql).map(|output| output.to_string());
                    let mut again = database();
                    let output = again.execute(sql).unwrap().to_string();
                    assert_eq!(expected.unwrap(), output, "{sql}");
                    return looks;
                }
                Err(FerrousDBError::Interrupted) => {}
                Err(err) => panic!("{sql}, at {looks}: {err}"),
            }
            // Comparing all of it is most of the time that this takes.
            if looks < 50 || looks % 7 == 0 {
                assert!(contents(&conn) == before, "{sql}, at {looks}");
                let found = conn.check_integrity().unwrap();
                assert!(found.problems.is_empty(), "{sql}, at {looks}: {found:?}");
            }
        }
        unreachable!()
    }

    #[test]
    fn one_that_changes_the_database_changes_nothing_wherever_it_stops() {
        for sql in [
            "INSERT INTO parents VALUES (20, 200, 'new'), (21, 210, 'new'), (22, 220, 'new')",
            "INSERT INTO log SELECT t, n FROM parents WHERE n > 20",
            "INSERT INTO parents VALUES (1, 1, 'x') ON CONFLICT (id) DO UPDATE SET t = 'again'",
            "UPDATE parents SET n = n + 1",
            "UPDATE parents SET t = 'x' WHERE id IN (SELECT parent FROM children) RETURNING id",
            "UPDATE parents SET n = c.id + 500 FROM children c WHERE c.parent = parents.id AND c.id < 11",
            "DELETE FROM parents WHERE id < 5",
            "DELETE FROM parents",
            "CREATE TABLE copied AS SELECT p.id, c.v FROM parents p JOIN children c ON c.parent = p.id",
            "CREATE INDEX by_t ON parents (t, n)",
            "CREATE UNIQUE INDEX one_t ON parents (t)",
            "CREATE FULLTEXT INDEX words ON docs (body)",
            "CREATE VECTOR INDEX places ON docs (place) USING l2",
            "ALTER TABLE parents ADD COLUMN more INTEGER DEFAULT 3",
            "ALTER TABLE docs DROP COLUMN body",
            "ANALYZE",
        ] {
            for in_transaction in [false, true] {
                let moments = stop_everywhere(sql, in_transaction);
                assert!(moments > 3, "{sql}: {moments}");
            }
        }
        assert!(stop_everywhere("VACUUM", false) > 30);
        // It lets all the pages of the table go in one step.
        for in_transaction in [false, true] {
            assert!(stop_everywhere("DROP TABLE docs", in_transaction) > 0);
            // And this one looks as it reads a page, which the table has one of.
            let copied = "CREATE TABLE copied AS SELECT id, n * 2 AS twice, t || '!' AS told \
                          FROM parents WHERE n % 20 = 0";
            assert!(stop_everywhere(copied, in_transaction) > 0);
        }
    }

    #[test]
    fn one_that_reads_gives_all_or_nothing_wherever_it_stops() {
        let conn = database();
        for sql in [
            "SELECT * FROM parents",
            "SELECT COUNT(*) FROM parents a CROSS JOIN parents b CROSS JOIN children c",
            "SELECT p.t, c.v FROM parents p JOIN children c ON c.parent = p.id ORDER BY c.v DESC",
            "SELECT p.t, c.v FROM parents p FULL JOIN children c ON c.parent = p.id AND c.v > 4",
            "SELECT * FROM sums ORDER BY total LIMIT 2",
            "SELECT parent, COUNT(*), MAX(v) FROM children GROUP BY parent HAVING COUNT(*) > 1",
            "SELECT DISTINCT n % 3 FROM parents ORDER BY 1",
            "SELECT id, SUM(v) OVER (PARTITION BY parent ORDER BY id) FROM children",
            "SELECT n FROM parents UNION SELECT id FROM children EXCEPT SELECT 10",
            "WITH RECURSIVE up (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM up WHERE n < 50)
             SELECT SUM(n) FROM up",
            "SELECT t, (SELECT COUNT(*) FROM children c WHERE c.parent = p.id) FROM parents p",
            "SELECT t FROM parents p WHERE EXISTS
                (SELECT 1 FROM children c WHERE c.parent = p.id AND c.v > p.n - 20)",
            "SELECT id FROM docs WHERE FTS_MATCH(body, 'word3')",
        ] {
            let expected = conn.query(sql).unwrap();
            let mut moments = 0;
            loop {
                match stopped_after(moments, || conn.query(sql)) {
                    Ok(given) => {
                        assert_eq!(
                            given.to_string(),
                            expected.to_string(),
                            "{sql}, at {moments}"
                        );
                        break;
                    }
                    Err(FerrousDBError::Interrupted) => moments += 1,
                    Err(err) => panic!("{sql}, at {moments}: {err}"),
                }
            }
            assert!(moments > 1, "{sql}: {moments}");
        }
    }

    fn ticks_until_it_stops(most: u32) -> Option<u32> {
        (0..most).find(|_| tick().is_err())
    }

    #[test]
    fn nothing_stops_a_statement_without_a_limit() {
        let handle = InterruptHandle::default();
        let running = start(None, &handle);
        assert!(!is_watched());
        handle.interrupt();
        assert_eq!(ticks_until_it_stops(10 * EVERY), None);
        running.ended(Ok(())).unwrap();
    }

    #[test]
    fn one_that_was_stopped_stays_so_until_it_ends() {
        let handle = InterruptHandle::default();
        let others = handle.clone();
        let running = start(None, &handle);
        assert_eq!(ticks_until_it_stops(10 * EVERY), None);
        others.interrupt();
        assert!(ticks_until_it_stops(EVERY + 1).is_some());
        assert_eq!(ticks_until_it_stops(1), Some(0));
        // A part of it does not start again, and does not end it.
        let part = start(Some(u64::MAX), &handle);
        assert!(check().is_err());
        assert!(part.ended(Ok(())).is_ok());
        assert!(check().is_err());
        // It has found another way, and is told why it should not have.
        let ended = running.ended(Ok(()));
        assert!(matches!(ended, Err(FerrousDBError::Interrupted)));
        // What was asked before the next one starts is not for it.
        let next = start(None, &handle);
        assert!(check().is_ok());
        next.ended(Ok(())).unwrap();
        assert!(!is_watched());
    }

    #[test]
    fn a_change_that_is_kept_is_not_stopped() {
        let handle = InterruptHandle::default();
        let others = handle.clone();
        let running = start(None, &handle);
        let change = start_change();
        {
            let of_a_trigger = start_change();
            finish_change(&of_a_trigger).unwrap();
        }
        others.interrupt();
        assert!(finish_change(&change).is_err());
        assert!(running.ended(Ok(())).is_err());

        let running = start(None, &handle);
        let change = start_change();
        finish_change(&change).unwrap();
        others.interrupt();
        assert_eq!(ticks_until_it_stops(10 * EVERY), None);
        running.ended(Ok(())).unwrap();
    }

    #[test]
    fn time_runs_out() {
        let running = start(Some(0), &InterruptHandle::default());
        assert_eq!(ticks_until_it_stops(1), Some(0));
        let err = running.ended(Ok(())).unwrap_err();
        let told = "Execution limit exceeded: the statement ran for longer than timeout_ms (0)";
        assert_eq!(err.to_string(), told);
    }

    #[test]
    fn a_stop_after_the_last_tick_is_seen_before_returning_rows() {
        let handle = InterruptHandle::default();
        let other = handle.clone();
        let running = start(None, &handle);
        tick().unwrap();
        other.interrupt();
        assert!(matches!(
            running.ended(Ok(())),
            Err(FerrousDBError::Interrupted)
        ));
        let conn = Database::in_memory().connect();
        // Reading a constant only ticks once. The second check is at the end.
        let rows = stopped_after(1, || conn.query("SELECT 1"));
        assert!(matches!(rows, Err(FerrousDBError::Interrupted)));
    }

    #[test]
    fn a_sort_stops_in_the_middle() {
        let handle = InterruptHandle::default();
        let others = handle.clone();
        let mut items: Vec<u32> = (0..10_000).map(|n| n * 7919 % 10_007).collect();
        let mut expected = items.clone();
        expected.sort_unstable();

        let running = start(None, &handle);
        let mut compared = 0;
        let sorted = sort_by(&mut items, |one, other| {
            compared += 1;
            if compared == 1000 {
                others.interrupt();
            }
            one.cmp(other)
        });
        assert!(sorted.is_err());
        assert!(compared <= 1000 + EVERY, "{compared}");
        drop(running);

        let _running = start(None, &handle);
        sort_by(&mut items, Ord::cmp).unwrap();
        assert_eq!(items, expected);
        // A panic of what compares them is still one.
        let broken = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = sort_by(&mut items, |_, _| std::panic::resume_unwind(Box::new(1)));
        }));
        assert!(broken.unwrap_err().is::<i32>());
    }
}
