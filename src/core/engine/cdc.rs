//! Change Data Capture (CDC) event hub and multi-subscriber streaming API.
//!
//! Subscribers attach via `Database::subscribe_cdc()` and receive committed
//! `Insert`, `Update`, `Delete`, `Ddl`, and `Commit` events in exact commit
//! order with monotonically increasing LSNs. Zero overhead when no subscriber
//! is attached.

use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError, TrySendError},
        Arc, Mutex,
    },
    time::Duration,
};

use crate::core::row::DataType;

/// Default bounded channel capacity per CDC subscriber (events).
/// When a slow consumer falls behind by more than this many events, new events
/// are dropped non-blockingly and counted in [`CdcSubscription::dropped_count`]
/// so writers are never stalled and memory stays bounded.
pub const DEFAULT_CDC_CAPACITY: usize = 4096;

/// One committed database mutation emitted to CDC subscribers.
#[derive(Debug, Clone, PartialEq)]
pub enum CdcEvent {
    Insert {
        lsn: u64,
        table: String,
        row_id: i64,
        values: Vec<Option<DataType>>,
    },
    Update {
        lsn: u64,
        table: String,
        row_id: i64,
        old: Vec<Option<DataType>>,
        new: Vec<Option<DataType>>,
    },
    Delete {
        lsn: u64,
        table: String,
        row_id: i64,
        old: Vec<Option<DataType>>,
    },
    Ddl {
        lsn: u64,
        summary: String,
    },
    Commit {
        lsn: u64,
    },
}

/// Active CDC subscriber handle returned by `Database::subscribe_cdc()` or
/// `Database::subscribe_cdc_bounded()`.
pub struct CdcSubscription {
    rx: Receiver<CdcEvent>,
    dropped: Arc<AtomicU64>,
    capacity: usize,
}

impl CdcSubscription {
    pub fn try_recv(&self) -> Result<CdcEvent, TryRecvError> {
        self.rx.try_recv()
    }

    pub fn recv(&self) -> Option<CdcEvent> {
        self.rx.recv().ok()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<CdcEvent, RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    /// Number of CDC events dropped because this subscriber's bounded queue was full.
    pub fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Configured bounded queue capacity (in events) for this subscriber.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Drains all currently queued CDC events without blocking.
    pub fn drain(&self) -> Vec<CdcEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

struct SubscriberSlot {
    tx: SyncSender<CdcEvent>,
    dropped: Arc<AtomicU64>,
}

/// Thread-safe multi-subscriber CDC broadcaster owned by `DatabaseInner`.
#[derive(Default)]
pub(crate) struct CdcHub {
    next_lsn: AtomicU64,
    subscribers: Mutex<Vec<SubscriberSlot>>,
}

impl CdcHub {
    pub(crate) fn subscribe(&self) -> CdcSubscription {
        self.subscribe_bounded(DEFAULT_CDC_CAPACITY)
    }

    pub(crate) fn subscribe_bounded(&self, capacity: usize) -> CdcSubscription {
        let cap = capacity.max(1);
        let (tx, rx) = mpsc::sync_channel(cap);
        let dropped = Arc::new(AtomicU64::new(0));
        self.subscribers.lock().unwrap().push(SubscriberSlot {
            tx,
            dropped: Arc::clone(&dropped),
        });
        CdcSubscription {
            rx,
            dropped,
            capacity: cap,
        }
    }

    pub(crate) fn has_subscribers(&self) -> bool {
        !self.subscribers.lock().unwrap().is_empty()
    }

    pub(crate) fn next_lsn(&self) -> u64 {
        self.next_lsn.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub(crate) fn publish_batch(&self, events: &[CdcEvent]) {
        if events.is_empty() {
            return;
        }
        let mut subs = self.subscribers.lock().unwrap();
        if subs.is_empty() {
            return;
        }
        subs.retain(|slot| {
            for ev in events {
                match slot.tx.try_send(ev.clone()) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        slot.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        return false;
                    }
                }
            }
            true
        });
    }
}
