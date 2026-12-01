//! Per-thread post-activation heap allocation counter for `esop-master`.
use serde::Serialize;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
    static DEALLOCATIONS: Cell<u64> = const { Cell::new(0) };
    static REALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

#[derive(Clone, Copy, Debug, Default, Serialize, Eq, PartialEq)]
pub struct AllocationCounts {
    pub allocations: u64,
    pub deallocations: u64,
    pub reallocations: u64,
}

impl AllocationCounts {
    pub const fn is_zero(self) -> bool {
        self.allocations == 0 && self.deallocations == 0 && self.reallocations == 0
    }
}

pub fn counts() -> AllocationCounts {
    AllocationCounts {
        allocations: ALLOCATIONS.with(Cell::get),
        deallocations: DEALLOCATIONS.with(Cell::get),
        reallocations: REALLOCATIONS.with(Cell::get),
    }
}

pub fn reset() {
    ALLOCATIONS.with(|c| c.set(0));
    DEALLOCATIONS.with(|c| c.set(0));
    REALLOCATIONS.with(|c| c.set(0));
}

pub struct ActivatedScope {
    previous: bool,
}

pub fn enter() -> ActivatedScope {
    ActivatedScope {
        previous: ACTIVE.with(|active| active.replace(true)),
    }
}

impl Drop for ActivatedScope {
    fn drop(&mut self) {
        ACTIVE.with(|active| active.set(self.previous));
    }
}

fn record(counter: &'static std::thread::LocalKey<Cell<u64>>) {
    if ACTIVE.try_with(Cell::get).unwrap_or(false) {
        let _ = counter.try_with(|c| c.set(c.get().saturating_add(1)));
    }
}

pub struct CountingAllocator;

// SAFETY: delegates directly to System with identical layout and pointer;
// tracking touches only const-initialized thread-local cells.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(&ALLOCATIONS);
        // SAFETY: delegated GlobalAlloc contract from caller.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(&ALLOCATIONS);
        // SAFETY: delegated GlobalAlloc contract from caller.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        record(&DEALLOCATIONS);
        // SAFETY: delegated GlobalAlloc contract from caller.
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(&REALLOCATIONS);
        // SAFETY: delegated GlobalAlloc contract from caller.
        unsafe { System.realloc(pointer, layout, size) }
    }
}
