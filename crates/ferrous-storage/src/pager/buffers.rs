//! The memory of the pages.
//!
//! Memory that a process never used costs more to be given than a page costs to
//! be read into it: the system finds it, and clears it, the first time that each
//! 4 KiB of it are written to. A database that is closed, or a transaction that
//! is committed, lets go of many pages at once, which the allocator may give back
//! to the system. So some of them are kept here, for the next ones of any
//! database of the process.

use std::sync::{Arc, Mutex, PoisonError};

use crate::page::DEFAULT_PAGE_SIZE;

/// How many pages are kept: 1 MiB.
const KEPT: usize = 256;

/// Pages that nobody else holds, with what they last had.
static FREE: Mutex<Vec<Arc<[u8]>>> = Mutex::new(Vec::new());

/// A page for all of it to be written over: it may have anything.
pub(super) fn any_page(page_size: usize) -> Arc<[u8]> {
    if page_size == DEFAULT_PAGE_SIZE as usize {
        let mut free = FREE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(page) = free.pop() {
            return page;
        }
    }
    std::iter::repeat_n(0u8, page_size).collect()
}

/// A page of zeros.
pub(super) fn zero_page(page_size: usize) -> Arc<[u8]> {
    let mut page = any_page(page_size);
    Arc::get_mut(&mut page)
        .expect("nobody else holds it")
        .fill(0);
    page
}

/// Keeps what there is room for of `pages`, if nobody holds them.
pub(super) fn let_go(pages: impl IntoIterator<Item = Arc<[u8]>>) {
    let mut pages = pages.into_iter();
    let mut free = FREE.lock().unwrap_or_else(PoisonError::into_inner);
    while free.len() < KEPT {
        let Some(mut page) = pages.next() else {
            return;
        };
        if page.len() == DEFAULT_PAGE_SIZE as usize && Arc::get_mut(&mut page).is_some() {
            free.push(page);
        }
    }
}
