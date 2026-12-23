//! Running out of memory without ending the process: allocations that report it as an error.

use std::collections::TryReserveError;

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
