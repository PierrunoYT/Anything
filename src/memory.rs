//! Running out of memory without ending the process: allocations that report it as an error, for
//! the big tables, and a reserve ([`Reserve`]) for all the small ones, in the window and in
//! libraries, that end the process when they fail.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::TryReserveError;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::time::Duration;

// The tests have an allocator of their own, which refuses chosen allocations.
#[cfg_attr(not(test), global_allocator)]
static ALLOC: Reserve<System> = Reserve::new(System, 100, Duration::from_millis(100));

/// How much is kept aside: enough for the window to go on for a while, and small next to an index.
const RESERVE: Layout = match Layout::from_size_align(32 << 20, 16) {
    Ok(layout) => layout,
    Err(_) => panic!("a valid layout"),
};
/// The reserve is for allocations up to this size, unless the thread is a patient one
/// ([`patiently`]). Bigger ones are the tables of an index or a search, whose code handles the
/// failure and frees what it holds; giving them the reserve would only use it up.
const SMALL: usize = 4 << 20;

thread_local! {
    /// Set in [`patiently`]. Needs no destructor, so the allocator can read it at any time.
    static PATIENT: Cell<bool> = const { Cell::new(false) };
}

/// An allocator that keeps memory aside. When an allocation fails that would end the process, the
/// reserve is freed and the allocation tried again, then again for a while (`tries` times, `pause`
/// apart), as the scan or search that used up the memory fails and frees its own.
struct Reserve<A> {
    inner: A,
    /// The memory kept aside; null once it was needed, until [`Reserve::refill`].
    block: AtomicPtr<u8>,
    tries: u32,
    pause: Duration,
}

impl<A: GlobalAlloc> Reserve<A> {
    const fn new(inner: A, tries: u32, pause: Duration) -> Self {
        Reserve { inner, block: AtomicPtr::new(null_mut()), tries, pause }
    }

    fn is_empty(&self) -> bool {
        self.block.load(Ordering::Relaxed).is_null()
    }

    /// Sets the memory aside (again), if it is not. False when it is not available.
    fn refill(&self) -> bool {
        if !self.is_empty() {
            return true;
        }
        // SAFETY: the layout's size is not zero.
        let block = unsafe { self.inner.alloc(RESERVE) };
        if block.is_null() {
            return false;
        }
        if self.block.compare_exchange(null_mut(), block, Ordering::AcqRel, Ordering::Relaxed).is_err() {
            // SAFETY: allocated above with this layout; another thread's block was kept.
            unsafe { self.inner.dealloc(block, RESERVE) };
        }
        true
    }

    fn release(&self) {
        let block = self.block.swap(null_mut(), Ordering::AcqRel);
        if !block.is_null() {
            // SAFETY: allocated in `refill` with this layout, and the swap made it this call's.
            unsafe { self.inner.dealloc(block, RESERVE) };
        }
    }

    /// Tries a failed allocation of `size` bytes again with the reserve freed. Must not allocate.
    #[cold]
    fn rescue(&self, size: usize, allocate: impl Fn() -> *mut u8) -> *mut u8 {
        if size > SMALL && !PATIENT.get() {
            return null_mut();
        }
        for attempt in 0..=self.tries {
            if attempt > 0 {
                std::thread::sleep(self.pause);
            }
            self.release();
            let p = allocate();
            if !p.is_null() {
                return p;
            }
        }
        null_mut()
    }
}

// SAFETY: every block comes from `inner`, which gets the same layouts back; `rescue` returns null
// or what `inner` returned for the same request.
unsafe impl<A: GlobalAlloc> GlobalAlloc for Reserve<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller keeps the contract of `alloc`.
        let allocate = || unsafe { self.inner.alloc(layout) };
        let p = allocate();
        if p.is_null() { self.rescue(layout.size(), allocate) } else { p }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller keeps the contract of `alloc_zeroed`.
        let allocate = || unsafe { self.inner.alloc_zeroed(layout) };
        let p = allocate();
        if p.is_null() { self.rescue(layout.size(), allocate) } else { p }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller keeps the contract of `realloc`; a failed one leaves `ptr` as it was,
        // so it can be tried again.
        let allocate = || unsafe { self.inner.realloc(ptr, layout, new_size) };
        let p = allocate();
        if p.is_null() { self.rescue(new_size, allocate) } else { p }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `inner` with this layout.
        unsafe { self.inner.dealloc(ptr, layout) }
    }
}

/// Sets the reserve aside: when the process starts, and again once memory is free after it was
/// needed. Returns whether it is there.
pub fn refill() -> bool {
    ALLOC.refill()
}

/// Gets the memory for 1 MiB of the calling thread's stack now, for the window's thread, which
/// calls deep into `egui` and the graphics driver. Windows otherwise gets it as the stack grows,
/// and ends the process when there is none; the 256 KiB `build.rs` sets for every thread are too
/// little here.
#[inline(never)]
pub fn commit_stack() {
    // Such a big frame has every page of it touched on entry; pages stay once they are there.
    std::hint::black_box(&mut [0u8; 1 << 20]);
}

/// Whether the reserve was needed and there has not been the memory to set it aside again.
pub fn is_low() -> bool {
    ALLOC.is_empty()
}

/// Runs `f` with this thread's big allocations using the reserve and waiting for memory as well:
/// for code that does not handle their failure, such as the window's.
pub fn patiently<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            PATIENT.set(self.0);
        }
    }
    let _restore = Restore(PATIENT.replace(true));
    f()
}

/// The memory for a table was not available.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutOfMemory;

impl From<TryReserveError> for OutOfMemory {
    fn from(_: TryReserveError) -> Self {
        OutOfMemory
    }
}

/// `v.push(item)`, or an error instead of aborting when the memory is not available.
#[inline]
pub fn try_push<T>(v: &mut Vec<T>, item: T) -> Result<(), OutOfMemory> {
    v.try_reserve(1)?;
    v.push(item);
    Ok(())
}

/// An empty vector with room for exactly `n` items, or an error instead of aborting when the
/// memory is not available.
pub fn try_room<T>(n: usize) -> Result<Vec<T>, TryReserveError> {
    let mut v = Vec::new();
    v.try_reserve_exact(n)?;
    Ok(v)
}

/// Whether `bytes` more bytes can be had now, in one piece: asked before code that would end the
/// process without them, such as a library's.
pub fn has_room(bytes: usize) -> bool {
    // The black box keeps the compiler from leaving out an allocation nothing uses.
    std::hint::black_box(try_room::<u8>(bytes)).is_ok()
}

/// `n` copies of `value`, or an error instead of aborting when the memory is not available.
pub fn try_filled<T: Clone>(n: usize, value: T) -> Result<Vec<T>, TryReserveError> {
    let mut v = try_room(n)?;
    v.resize(n, value);
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A computer with this many bytes of memory left.
    struct Limited(Mutex<usize>);

    // SAFETY: everything is passed on to the system allocator, or refused with a null pointer.
    unsafe impl GlobalAlloc for Limited {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let mut left = self.0.lock().unwrap();
            let Some(rest) = left.checked_sub(layout.size()) else { return null_mut() };
            *left = rest;
            // SAFETY: the caller keeps the contract of `alloc`.
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            *self.0.lock().unwrap() += layout.size();
            // SAFETY: `ptr` came from the system allocator with this layout.
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    fn limited(left: usize, tries: u32) -> Reserve<Limited> {
        let reserve = Reserve::new(Limited(Mutex::new(RESERVE.size() + left)), tries, Duration::from_millis(5));
        assert!(reserve.is_empty() && reserve.refill() && !reserve.is_empty());
        reserve
    }

    fn layout(size: usize) -> Layout {
        Layout::from_size_align(size, 8).unwrap()
    }

    /// A small allocation that failed ended the process, wherever it was made.
    #[test]
    fn small_allocations_get_the_reserve() {
        let reserve = limited(100, 0);
        // SAFETY: valid layouts of nonzero size, each freed once with the layout it has then.
        unsafe {
            let first = reserve.alloc(layout(100));
            assert!(!first.is_null() && !reserve.is_empty(), "the reserve was not needed yet");
            let grown = reserve.realloc(first, layout(100), 1000);
            assert!(!grown.is_null() && reserve.is_empty());
            let zeroed = reserve.alloc_zeroed(layout(1000));
            assert!(!zeroed.is_null() && *zeroed == 0);
            assert!(!reserve.refill(), "there is no memory for it yet");
            reserve.dealloc(grown, layout(1000));
            reserve.dealloc(zeroed, layout(1000));
        }
        assert!(reserve.refill() && !reserve.is_empty());
        reserve.release();
    }

    /// The tables of an index fail at once, as their code expects, and leave the reserve alone; the
    /// window's textures do not.
    #[test]
    fn big_allocations_get_the_reserve_only_on_patient_threads() {
        let reserve = limited(0, 0);
        let big = layout(SMALL + 1);
        // SAFETY: a valid layout of nonzero size, freed once.
        unsafe {
            assert!(reserve.alloc(big).is_null() && !reserve.is_empty());
            let p = patiently(|| reserve.alloc(big));
            assert!(!p.is_null() && reserve.is_empty());
            reserve.dealloc(p, big);
        }
        assert!(!PATIENT.get(), "patience ends with the closure");
    }

    /// Once the reserve is used up as well, an allocation waits for memory another thread frees,
    /// but not for ever.
    #[test]
    fn allocations_wait_for_memory() {
        let reserve = limited(0, 1000);
        let all = layout(RESERVE.size());
        // SAFETY: valid layouts of nonzero size, each freed once.
        unsafe {
            let held = patiently(|| reserve.alloc(all)) as usize;
            assert_ne!(held, 0);
            let p = std::thread::scope(|s| {
                s.spawn(|| {
                    std::thread::sleep(Duration::from_millis(50));
                    reserve.dealloc(held as *mut u8, all);
                });
                reserve.alloc(layout(100))
            });
            assert!(!p.is_null());
            reserve.dealloc(p, layout(100));

            let gives_up = limited(0, 2);
            let held = patiently(|| gives_up.alloc(all));
            assert!(gives_up.alloc(layout(100)).is_null());
            gives_up.dealloc(held, all);
        }
    }
}
