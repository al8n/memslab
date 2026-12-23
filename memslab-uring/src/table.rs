//! What the ring's tables have in common.

use core::mem::size_of;

use crate::error::OutOfMemory;

/// An empty `Vec` with room for `len` places, which it never outgrows.
#[inline]
pub(crate) fn reserve<T>(len: u32) -> Result<Vec<T>, OutOfMemory> {
  let mut places = Vec::new();
  match places.try_reserve_exact(len as usize) {
    Ok(()) => Ok(places),
    Err(_) => Err(OutOfMemory::new(
      (len as usize).saturating_mul(size_of::<T>()),
    )),
  }
}

#[cfg(test)]
mod tests;
