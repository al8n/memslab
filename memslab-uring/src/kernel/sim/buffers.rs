//! The kernel's side of a ring of buffers.
//!
//! It finds the parts of an entry by their offsets, and shares nothing with the
//! side that writes them.

use core::{
  ptr::NonNull,
  sync::atomic::{AtomicU16, Ordering},
};
use std::thread;

use rustix::io_uring::io_uring_ptr;

/// The length of an entry, and where its parts lie. In the first entry the tail
/// of the ring lies behind the number.
const ENTRY: usize = 16;
const LEN: usize = 8;
const NUMBER: usize = 12;
const TAIL: usize = 14;

/// A buffer that the kernel has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Lent {
  pub(crate) at: *mut u8,
  pub(crate) len: u32,
  pub(crate) number: u16,
}

/// A ring of buffers, as the kernel keeps it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Buffers {
  entries: NonNull<u8>,
  /// How many entries there are: a power of two.
  len: u32,
  /// How many buffers were used so far. It wraps.
  head: u16,
}

impl Buffers {
  /// The ring of `len` buffers at `entries`.
  ///
  /// # Safety
  ///
  /// So many entries lie there, for as long as this is used.
  pub(crate) unsafe fn new(entries: NonNull<u8>, len: u32) -> Self {
    Self {
      entries,
      len,
      head: 0,
    }
  }

  fn tail(&self) -> u16 {
    // SAFETY: it lies in the first entry.
    let at = unsafe { self.entries.add(TAIL) };
    // SAFETY: it is aligned, and both sides access it as an atomic.
    unsafe { AtomicU16::from_ptr(at.as_ptr().cast()) }.load(Ordering::Acquire)
  }

  /// How many buffers the kernel has.
  pub(crate) fn count(&self) -> u16 {
    let count = self.tail().wrapping_sub(self.head);
    // A test that has failed drops its ring, which comes by here too. A second panic
    // would end the process before the first one is told.
    let fits = u32::from(count) <= self.len || thread::panicking();
    assert!(
      fits,
      "a buffer is lent twice: {count} in {} places",
      self.len
    );
    count
  }

  /// The buffer `behind` places behind the next one.
  fn at(&self, behind: u16) -> Lent {
    let place = usize::from(self.head.wrapping_add(behind)) & (self.len as usize - 1);
    // SAFETY: the place is below the number of entries.
    let entry = unsafe { self.entries.add(ENTRY * place) };
    // SAFETY: the address comes first. The ring wrote the entry before the tail
    // that covers it.
    let at = unsafe { entry.cast::<io_uring_ptr>().read() }.ptr.cast();
    // SAFETY: the length lies inside the entry.
    let len = unsafe { entry.add(LEN) };
    // SAFETY: as for the address, and the length is aligned.
    let len = unsafe { len.cast::<u32>().read() };
    // SAFETY: the number lies inside the entry.
    let number = unsafe { entry.add(NUMBER) };
    // SAFETY: as for the length.
    let number = unsafe { number.cast::<u16>().read() };
    Lent { at, len, number }
  }

  /// The next buffer, if there is one. It stays the next one until it is used.
  pub(crate) fn next(&self) -> Option<Lent> {
    (self.count() > 0).then(|| self.at(0))
  }

  /// The next buffer is used.
  pub(crate) fn used(&mut self) {
    assert!(self.count() > 0, "a buffer that is not there");
    self.head = self.head.wrapping_add(1);
  }

  /// Every buffer that the kernel has, the next one first.
  pub(crate) fn all(&self) -> Vec<Lent> {
    (0..self.count()).map(|behind| self.at(behind)).collect()
  }
}
