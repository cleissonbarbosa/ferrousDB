//! Runtime-agnostic Asynchronous I/O layer (`std::future::Future` without
//! external runtime dependencies — compatible with `tokio`, `smol`, `futures`,
//! and custom executors).
//!
//! [`AsyncVfs`] models non-blocking page I/O futures, and [`ThreadedAsyncVfs`]
//! executes blocking storage/VFS operations on a dedicated background worker
//! pool with genuine `Waker` notification so async tasks never stall the
//! caller's executor thread.

#[cfg(not(target_arch = "wasm32"))]
use std::{
    collections::VecDeque,
    sync::{Condvar, OnceLock},
};
use std::{
    future::Future,
    io,
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

use crate::vfs::{OpenFlags, Vfs, VfsFile};

/// Boxed `Send` future returned by [`AsyncVfs`] operations.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Runtime-agnostic asynchronous Virtual File System trait.
pub trait AsyncVfs: Send + Sync + 'static {
    type File: AsyncVfsFile;

    fn open_async<'a>(
        &'a self,
        path: &'a Path,
        flags: OpenFlags,
    ) -> BoxFuture<'a, io::Result<Self::File>>;
    fn remove_async<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, io::Result<()>>;
    fn sync_dir_async<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, io::Result<()>>;
}

/// Runtime-agnostic asynchronous file handle trait.
pub trait AsyncVfsFile: Send + Sync + 'static {
    fn read_at_async(&self, offset: u64, len: usize) -> BoxFuture<'_, io::Result<Vec<u8>>>;
    fn write_at_async(&self, offset: u64, data: Vec<u8>) -> BoxFuture<'_, io::Result<usize>>;
    fn sync_all_async(&self) -> BoxFuture<'_, io::Result<()>>;
    fn len_async(&self) -> BoxFuture<'_, io::Result<u64>>;
}

// ===========================================================================
// Bounded I/O Worker Pool (replaces unbounded thread-per-call spawning)
// ===========================================================================

#[cfg(not(target_arch = "wasm32"))]
type IoJob = Box<dyn FnOnce() + Send + 'static>;

#[cfg(not(target_arch = "wasm32"))]
struct IoWorkerPool {
    queue: Arc<(Mutex<VecDeque<IoJob>>, Condvar)>,
    worker_count: usize,
}

#[cfg(not(target_arch = "wasm32"))]
impl IoWorkerPool {
    fn global() -> &'static Self {
        static POOL: OnceLock<IoWorkerPool> = OnceLock::new();
        POOL.get_or_init(|| {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(2, 8);
            let queue: Arc<(Mutex<VecDeque<IoJob>>, Condvar)> =
                Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
            for idx in 0..workers {
                let q = Arc::clone(&queue);
                let _ = std::thread::Builder::new()
                    .name(format!("ferrous-io-{idx}"))
                    .spawn(move || {
                        let (lock, cv) = &*q;
                        loop {
                            let job = {
                                let mut guard = lock.lock().unwrap();
                                while guard.is_empty() {
                                    guard = cv.wait(guard).unwrap();
                                }
                                guard.pop_front()
                            };
                            if let Some(work) = job {
                                let _ =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
                            }
                        }
                    });
            }
            Self {
                queue,
                worker_count: workers,
            }
        })
    }

    fn submit(&self, job: IoJob) {
        let (lock, cv) = &*self.queue;
        let mut guard = lock.lock().unwrap();
        guard.push_back(job);
        cv.notify_one();
    }

    fn worker_count(&self) -> usize {
        self.worker_count
    }
}

/// Returns the number of background worker threads in the bounded I/O pool.
pub fn io_worker_count() -> usize {
    #[cfg(not(target_arch = "wasm32"))]
    {
        IoWorkerPool::global().worker_count()
    }
    #[cfg(target_arch = "wasm32")]
    {
        1
    }
}

/// Future backed by a one-shot completion slot woken by the bounded I/O worker pool.
pub struct OffloadFuture<T: Send + 'static> {
    state: Arc<Mutex<OffloadState<T>>>,
}

struct OffloadState<T> {
    result: Option<T>,
    waker: Option<Waker>,
}

/// Runs `work` on the bounded background I/O worker pool and resolves an
/// [`OffloadFuture`] via its registered [`Waker`] when complete.
pub fn spawn_blocking_future<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> OffloadFuture<T> {
    #[cfg(target_arch = "wasm32")]
    {
        let output = work();
        let state = Arc::new(Mutex::new(OffloadState {
            result: Some(output),
            waker: None,
        }));
        OffloadFuture { state }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let state = Arc::new(Mutex::new(OffloadState {
            result: None,
            waker: None,
        }));
        let worker_state = Arc::clone(&state);
        IoWorkerPool::global().submit(Box::new(move || {
            let output = work();
            let mut guard = worker_state.lock().unwrap();
            guard.result = Some(output);
            if let Some(waker) = guard.waker.take() {
                waker.wake();
            }
        }));
        OffloadFuture { state }
    }
}

impl<T: Send + 'static> Future for OffloadFuture<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut guard = self.state.lock().unwrap();
        if let Some(val) = guard.result.take() {
            Poll::Ready(val)
        } else {
            guard.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

/// Adapts any synchronous [`Vfs`] into a non-blocking [`AsyncVfs`] by
/// offloading disk operations to background I/O threads with `Waker` wakeup.
pub struct ThreadedAsyncVfs<V: Vfs> {
    inner: Arc<V>,
}

impl<V: Vfs> ThreadedAsyncVfs<V> {
    pub fn new(inner: Arc<V>) -> Self {
        Self { inner }
    }
}

pub struct ThreadedAsyncFile<F: VfsFile> {
    inner: Arc<F>,
}

impl<V: Vfs> AsyncVfs for ThreadedAsyncVfs<V> {
    type File = ThreadedAsyncFile<V::File>;

    fn open_async<'a>(
        &'a self,
        path: &'a Path,
        flags: OpenFlags,
    ) -> BoxFuture<'a, io::Result<Self::File>> {
        let vfs = Arc::clone(&self.inner);
        let p = path.to_path_buf();
        Box::pin(spawn_blocking_future(move || {
            vfs.open(&p, flags)
                .map(|f| ThreadedAsyncFile { inner: Arc::new(f) })
        }))
    }

    fn remove_async<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, io::Result<()>> {
        let vfs = Arc::clone(&self.inner);
        let p = path.to_path_buf();
        Box::pin(spawn_blocking_future(move || vfs.delete(&p)))
    }

    fn sync_dir_async<'a>(&'a self, path: &'a Path) -> BoxFuture<'a, io::Result<()>> {
        let vfs = Arc::clone(&self.inner);
        let p = path.to_path_buf();
        Box::pin(spawn_blocking_future(move || vfs.sync_dir(&p)))
    }
}

impl<F: VfsFile> AsyncVfsFile for ThreadedAsyncFile<F> {
    fn read_at_async(&self, offset: u64, len: usize) -> BoxFuture<'_, io::Result<Vec<u8>>> {
        let file = Arc::clone(&self.inner);
        Box::pin(spawn_blocking_future(move || {
            let size = file.file_size()?;
            if offset >= size {
                return Ok(Vec::new());
            }
            let take = (len as u64).min(size - offset) as usize;
            let mut buf = vec![0u8; take];
            file.read_exact_at(offset, &mut buf)?;
            Ok(buf)
        }))
    }

    fn write_at_async(&self, offset: u64, data: Vec<u8>) -> BoxFuture<'_, io::Result<usize>> {
        let file = Arc::clone(&self.inner);
        Box::pin(spawn_blocking_future(move || {
            let n = data.len();
            file.write_all_at(offset, &data)?;
            Ok(n)
        }))
    }

    fn sync_all_async(&self) -> BoxFuture<'_, io::Result<()>> {
        let file = Arc::clone(&self.inner);
        Box::pin(spawn_blocking_future(move || file.sync_all()))
    }

    fn len_async(&self) -> BoxFuture<'_, io::Result<u64>> {
        let file = Arc::clone(&self.inner);
        Box::pin(spawn_blocking_future(move || file.file_size()))
    }
}

/// Minimal zero-dependency `block_on` executor (using `thread::park`) for
/// driving `std::future::Future`s in sync callers and tests.
pub fn block_on<F: Future>(mut fut: F) -> F::Output {
    use std::task::{RawWaker, RawWakerVTable};
    use std::thread::{self, Thread};

    fn clone_fn(ptr: *const ()) -> RawWaker {
        let arc = unsafe { Arc::from_raw(ptr as *const Thread) };
        let cloned = Arc::clone(&arc);
        std::mem::forget(arc);
        RawWaker::new(Arc::into_raw(cloned) as *const (), &VTABLE)
    }
    fn wake_fn(ptr: *const ()) {
        let arc = unsafe { Arc::from_raw(ptr as *const Thread) };
        arc.unpark();
    }
    fn wake_by_ref_fn(ptr: *const ()) {
        let arc = unsafe { Arc::from_raw(ptr as *const Thread) };
        arc.unpark();
        std::mem::forget(arc);
    }
    fn drop_fn(ptr: *const ()) {
        let _ = unsafe { Arc::from_raw(ptr as *const Thread) };
    }
    static VTABLE: RawWakerVTable = RawWakerVTable::new(clone_fn, wake_fn, wake_by_ref_fn, drop_fn);

    let thread = Arc::new(thread::current());
    let raw = RawWaker::new(Arc::into_raw(thread) as *const (), &VTABLE);
    let waker = unsafe { Waker::from_raw(raw) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = unsafe { Pin::new_unchecked(&mut fut) };

    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(val) => return val,
            Poll::Pending => thread::park(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::MemoryVfs;

    #[test]
    fn async_vfs_reads_and_writes_non_blocking() {
        let mem = Arc::new(MemoryVfs::new());
        let avfs = ThreadedAsyncVfs::new(mem);

        block_on(async {
            let file = avfs
                .open_async(Path::new("async.bin"), OpenFlags::READ_WRITE_CREATE)
                .await
                .unwrap();
            let written = file
                .write_at_async(0, b"hello async vfs".to_vec())
                .await
                .unwrap();
            assert_eq!(written, 15);
            file.sync_all_async().await.unwrap();
            assert_eq!(file.len_async().await.unwrap(), 15);
            let read = file.read_at_async(0, 64).await.unwrap();
            assert_eq!(read, b"hello async vfs");
        });
    }

    #[test]
    fn bounded_io_worker_pool_executes_many_tasks_without_unbounded_threads() {
        assert!((2..=8).contains(&io_worker_count()));
        let futs: Vec<_> = (0..128usize)
            .map(|i| spawn_blocking_future(move || i * 2 + 1))
            .collect();
        let sum: usize = futs.into_iter().map(block_on).sum();
        assert_eq!(sum, 128 * 128);
    }
}
