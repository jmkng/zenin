use core::sync::atomic::{AtomicUsize, Ordering};
use libc::{_SC_PAGESIZE, sysconf};
use std::sync::atomic::Ordering::{AcqRel, Acquire};

static CACHED_PAGE_SIZE: AtomicUsize = AtomicUsize::new(0);

pub fn page_size() -> usize {
    let cached = CACHED_PAGE_SIZE.load(Acquire);
    if cached != 0 {
        return cached;
    }

    let size = read_page_size();
    debug_assert!(size > 0, "System page size is zero");

    match CACHED_PAGE_SIZE.compare_exchange(0, size, AcqRel, Acquire) {
        Ok(_) => size,
        Err(existing) => existing,
    }
}

#[cfg(unix)]
fn read_page_size() -> usize {
    let val = unsafe { sysconf(_SC_PAGESIZE) };
    val as usize
}
