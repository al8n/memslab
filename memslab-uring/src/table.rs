//! What the ring's tables have in common.

use core::{
  mem::{forget, size_of, take},
  ops::{Deref, DerefMut},
};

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

/// The places of a table that the kernel may use, or whose memory it may use.
///
/// While they are [held](Self::hold), dropping them frees nothing: neither the
/// table nor what is in it.
#[derive(Debug)]
pub(crate) struct Held<T> {
  places: Vec<T>,
  held: bool,
}

impl<T> Held<T> {
  #[inline]
  pub(crate) const fn new(places: Vec<T>) -> Self {
    Self {
      places,
      held: false,
    }
  }

  /// Says whether the kernel may use them. If it may, a drop leaks them.
  #[inline]
  pub(crate) const fn hold(&mut self, held: bool) {
    self.held = held;
  }
}

impl<T> Deref for Held<T> {
  type Target = [T];

  #[inline]
  fn deref(&self) -> &[T] {
    &self.places
  }
}

impl<T> DerefMut for Held<T> {
  #[inline]
  fn deref_mut(&mut self) -> &mut [T] {
    &mut self.places
  }
}

impl<T> Drop for Held<T> {
  #[inline]
  fn drop(&mut self) {
    if self.held {
      forget(take(&mut self.places));
    }
  }
}

#[cfg(test)]
mod tests;
