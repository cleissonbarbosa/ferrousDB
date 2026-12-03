//! Change Data Capture (CDC) event hub and multi-subscriber streaming API.
//!
//! Subscribers attach via `Database::subscribe_cdc()` and receive committed
//! `Insert`, `Update`, `Delete`, `Ddl`, and `Commit` events in exact commit
//! order with monotonically increasing LSNs. Zero overhead when no subscriber
//! is attached.

use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError},
        Mutex,
    },
    time::Duration,
};

use crate::core::row::DataType;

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

/// Active CDC subscriber handle returned by `Database::subscribe_cdc()`.
pub struct CdcSubscription {
    rx: Receiver<CdcEvent>,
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

    /// Drains all currently queued CDC events without blocking.
    pub fn drain(&self) -> Vec<CdcEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

/// Thread-safe multi-subscriber CDC broadcaster owned by `DatabaseInner`.
#[derive(Default)]
pub(crate) struct CdcHub {
    next_lsn: AtomicU64,
    subscribers: Mutex<Vec<Sender<CdcEvent>>>,
}

impl CdcHub {
    pub(crate) fn subscribe(&self) -> CdcSubscription {
        let (tx, rx) = mpsc::channel();
        self.subscribers.lock().unwrap().push(tx);
        CdcSubscription { rx }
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
        subs.retain(|tx| {
            for ev in events {
                if tx.send(ev.clone()).is_err() {
                    return false;
                }
            }
            true
        });
    }
}
