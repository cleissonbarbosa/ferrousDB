//! [`AsyncConnection`]: a [`Connection`] that async code keeps across
//! `.await`s, so that what a session holds, its transaction and savepoints,
//! its limits and its audit, lasts from one statement to the next.
//!
//! The connection lives on a thread of its own, which runs what it is sent,
//! one thing at a time and in the order it was sent. A future that waits for
//! it does not block the executor it is polled on. Statements of other
//! connections that wait for a lock take no thread from it, so a transaction
//! left open between `.await`s cannot keep its own `COMMIT` waiting behind
//! them, as it could on a pool of threads that all connections share.
//!
//! On `wasm32`, which has no threads, it runs what it is sent where it is
//! called, as [`AsyncDatabase`](super::database::AsyncDatabase) does there.

use std::{
    future::Future,
    sync::{Mutex, PoisonError},
};

#[cfg(not(target_arch = "wasm32"))]
use std::{
    panic::{self, AssertUnwindSafe},
    pin::Pin,
    sync::{mpsc, Arc},
    task::{Context, Poll, Waker},
    thread,
};

use crate::core::{
    engine::{
        database::{Connection, Database},
        safety::ExecutionLimits,
    },
    expr::params::Param,
    query::select::{Output, ResultSet},
    runtime::{error_handling::FerrousDBError, stop::InterruptHandle},
};

/// Stack of the thread a connection runs on. Only the part that gets used
/// takes up memory.
#[cfg(not(target_arch = "wasm32"))]
const STACK_BYTES: usize = 64 << 20;

/// Something for the connection to do, on its thread.
#[cfg(not(target_arch = "wasm32"))]
type Job = Box<dyn FnOnce(&mut Connection) + Send>;

/// An asynchronous session with a database: a [`Connection`] that lasts
/// across `.await`s. Made by [`AsyncDatabase::connect`] or
/// [`AsyncDatabase::connect_with_limits`].
///
/// Statements of one connection run one at a time, in the order their futures
/// are first polled. A transaction left open when the connection is dropped
/// is rolled back, as with [`Connection`].
///
/// [`AsyncDatabase::connect`]: super::database::AsyncDatabase::connect
/// [`AsyncDatabase::connect_with_limits`]: super::database::AsyncDatabase::connect_with_limits
pub struct AsyncConnection {
    #[cfg(not(target_arch = "wasm32"))]
    jobs: mpsc::Sender<Job>,
    #[cfg(target_arch = "wasm32")]
    conn: Mutex<Connection>,
    interrupt: InterruptHandle,
}

impl std::fmt::Debug for AsyncConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncConnection").finish_non_exhaustive()
    }
}

impl AsyncConnection {
    /// A connection to `db` with `limits`, on a thread of its own.
    pub(crate) fn open(db: Database, limits: ExecutionLimits) -> Result<Self, FerrousDBError> {
        let interrupt = InterruptHandle::default();
        #[cfg(target_arch = "wasm32")]
        {
            let mut conn = db.connect_with_limits(limits);
            conn.share_interrupt_handle(interrupt.clone());
            Ok(Self {
                conn: Mutex::new(conn),
                interrupt,
            })
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let spawn = |stack: Option<usize>| {
                let (jobs, queue) = mpsc::channel::<Job>();
                let (db, limits) = (db.clone(), limits.clone());
                let interrupt = interrupt.clone();
                let mut builder = thread::Builder::new().name("ferrous-connection".to_string());
                if let Some(bytes) = stack {
                    builder = builder.stack_size(bytes);
                }
                builder
                    .spawn(move || {
                        let mut conn = db.connect_with_limits(limits);
                        conn.share_interrupt_handle(interrupt);
                        while let Ok(job) = queue.recv() {
                            job(&mut conn);
                        }
                    })
                    .map(|_| jobs)
            };
            // Without the address space for the large stack, the usual one
            // has to do.
            let jobs = spawn(Some(STACK_BYTES)).or_else(|_| spawn(None))?;
            Ok(Self { jobs, interrupt })
        }
    }

    /// What stops the statement that this connection is running
    /// ([`Connection::interrupt_handle`]). Those that wait for it to end run
    /// after it. Dropping the future of a statement does not stop it.
    pub fn interrupt_handle(&self) -> InterruptHandle {
        self.interrupt.clone()
    }

    /// Runs `work` with the connection, on its thread, and gives back what it
    /// gives. Any method of [`Connection`] can be called this way. A panic in
    /// `work` is resumed where its future is polled, and leaves the
    /// connection open.
    pub async fn run<T, F>(&self, work: F) -> Result<T, FerrousDBError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, FerrousDBError> + Send + 'static,
    {
        #[cfg(target_arch = "wasm32")]
        {
            let mut conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
            work(&mut conn)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (reply, answer) = answer();
            let job: Job = Box::new(move |conn| {
                reply.give(panic::catch_unwind(AssertUnwindSafe(|| work(conn))));
            });
            self.jobs.send(job).map_err(|_| stopped())?;
            match answer.await {
                Some(Ok(result)) => result,
                Some(Err(panic)) => panic::resume_unwind(panic),
                None => Err(stopped()),
            }
        }
    }

    /// Parses and runs one SQL statement ([`Connection::execute`]).
    pub fn execute(
        &self,
        sql: impl Into<String>,
    ) -> impl Future<Output = Result<Output, FerrousDBError>> + Send + '_ {
        let sql = sql.into();
        self.run(move |conn| conn.execute(&sql))
    }

    /// Parses and runs one SQL statement with values for its parameters, `?`
    /// and `?1` ([`Connection::execute_with`]).
    pub fn execute_with<P: Into<Param>>(
        &self,
        sql: impl Into<String>,
        values: impl IntoIterator<Item = P>,
    ) -> impl Future<Output = Result<Output, FerrousDBError>> + Send + '_ {
        let sql = sql.into();
        let values: Vec<Param> = values.into_iter().map(Into::into).collect();
        self.run(move |conn| conn.execute_with(&sql, values))
    }

    /// Runs a read-only query ([`Connection::query`]). In a transaction it
    /// sees what the transaction has changed.
    pub fn query(
        &self,
        sql: impl Into<String>,
    ) -> impl Future<Output = Result<ResultSet, FerrousDBError>> + Send + '_ {
        let sql = sql.into();
        self.run(move |conn| conn.query(&sql))
    }

    /// Runs a read-only query with values for its parameters
    /// ([`Connection::query_with`]).
    pub fn query_with<P: Into<Param>>(
        &self,
        sql: impl Into<String>,
        values: impl IntoIterator<Item = P>,
    ) -> impl Future<Output = Result<ResultSet, FerrousDBError>> + Send + '_ {
        let sql = sql.into();
        let values: Vec<Param> = values.into_iter().map(Into::into).collect();
        self.run(move |conn| conn.query_with(&sql, values))
    }

    /// Starts a transaction ([`Connection::begin`]), which lasts until it is
    /// committed or rolled back, across `.await`s.
    pub fn begin(&self) -> impl Future<Output = Result<(), FerrousDBError>> + Send + '_ {
        self.run(Connection::begin)
    }

    /// Starts an optimistic concurrent transaction
    /// ([`Connection::begin_concurrent`]).
    pub fn begin_concurrent(&self) -> impl Future<Output = Result<(), FerrousDBError>> + Send + '_ {
        self.run(Connection::begin_concurrent)
    }

    /// Commits the open transaction ([`Connection::commit`]).
    pub fn commit(&self) -> impl Future<Output = Result<(), FerrousDBError>> + Send + '_ {
        self.run(Connection::commit)
    }

    /// Rolls back the open transaction ([`Connection::rollback`]).
    pub fn rollback(&self) -> impl Future<Output = Result<(), FerrousDBError>> + Send + '_ {
        self.run(Connection::rollback)
    }

    /// Whether a transaction is open ([`Connection::in_transaction`]).
    pub fn in_transaction(&self) -> impl Future<Output = Result<bool, FerrousDBError>> + Send + '_ {
        self.run(|conn| Ok(conn.in_transaction()))
    }

    /// Runs `work` in a transaction that is committed when it gives `Ok` and
    /// rolled back when it gives `Err` or panics ([`Connection::transaction`]),
    /// all of it on the connection's thread.
    pub fn transaction<T, F>(
        &self,
        work: F,
    ) -> impl Future<Output = Result<T, FerrousDBError>> + Send + '_
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T, FerrousDBError> + Send + 'static,
    {
        self.run(move |conn| conn.transaction(work))
    }

    /// Sets the limits the engine holds the next statements of this
    /// connection to ([`Connection::set_limits`]).
    pub fn set_limits(
        &self,
        limits: ExecutionLimits,
    ) -> impl Future<Output = Result<(), FerrousDBError>> + Send + '_ {
        self.run(move |conn| {
            conn.set_limits(limits);
            Ok(())
        })
    }
}

/// The error of a connection whose thread has stopped.
#[cfg(not(target_arch = "wasm32"))]
fn stopped() -> FerrousDBError {
    FerrousDBError::IoError(std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "the thread of the asynchronous connection has stopped; open another with AsyncDatabase::connect",
    ))
}

/// What a job gives back, or the panic it ended in.
#[cfg(not(target_arch = "wasm32"))]
type Outcome<T> = thread::Result<Result<T, FerrousDBError>>;

/// Where one answer is left for the future that waits for it.
#[cfg(not(target_arch = "wasm32"))]
struct Slot<T> {
    value: Option<T>,
    waker: Option<Waker>,
    /// The reply was dropped: no value will come.
    closed: bool,
}

/// The end that gives the answer.
#[cfg(not(target_arch = "wasm32"))]
struct Reply<T>(Arc<Mutex<Slot<T>>>);

/// The future of the answer: `None` if the reply was dropped without one.
#[cfg(not(target_arch = "wasm32"))]
struct Answer<T>(Arc<Mutex<Slot<T>>>);

#[cfg(not(target_arch = "wasm32"))]
fn answer<T>() -> (Reply<Outcome<T>>, Answer<Outcome<T>>) {
    let slot = Arc::new(Mutex::new(Slot {
        value: None,
        waker: None,
        closed: false,
    }));
    (Reply(Arc::clone(&slot)), Answer(slot))
}

#[cfg(not(target_arch = "wasm32"))]
impl<T> Reply<T> {
    fn give(self, value: T) {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        slot.value = Some(value);
        if let Some(waker) = slot.waker.take() {
            waker.wake();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<T> Drop for Reply<T> {
    fn drop(&mut self) {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        slot.closed = true;
        if let Some(waker) = slot.waker.take() {
            waker.wake();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<T> Future for Answer<T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(value) = slot.value.take() {
            return Poll::Ready(Some(value));
        }
        if slot.closed {
            return Poll::Ready(None);
        }
        slot.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}
