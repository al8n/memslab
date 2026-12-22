//! Memory for the arenas from the global allocator: in every build but `std`
//! on Linux, and under miri, which cannot run the system calls of
//! `mapped.rs`.
//!
//! # The capsule
//!
//! This module is a capsule (design §4). Each of its `unsafe` operations sits
//! in a block of its own:
//! - U1: `alloc(wanted)`, in `Memory::new`;
//! - U2: `dealloc(base, extent)`, in `Memory::release`;
//! - U16, in the unit tests and under miri only: the write of zeroes that
//!   stands in for `madvise`, in `Memory::discard`, and its pointer, U13a;
//! - U12, under `--cfg memslab_asan_poison` only: the call into `sanitize.rs`
//!   that poisons a new arena.
//!
//! Every field that these proofs read is private to this module (§4, rule 1).
//! `Memory` keeps the promises of `slab.rs`.
//!
//! # What it cannot do
//!
//! The memory is the allocator's, not ours to hand to the system: `madvise`
//! can fail on it, and on tagged memory (ARM MTE) it breaks the tags. So
//! `trim` gives nothing back here, and `lock` is an error.

use core::{alloc::Layout, ops::Range, ptr::NonNull};
use std::alloc::{alloc, dealloc};

use crate::{BuildError, ClassFault};

/// Whether `trim` gives memory back. In a shipped build it does not.
///
/// In the unit tests and under miri it runs in full, and `discard` writes the
/// zeroes that `madvise` leaves behind. So the tests see on every host which
/// bytes a trim takes, at any size of page, and miri reports one that touches
/// a slot that is out. A build whose free slots are poisoned for ASan cannot
/// write them.
pub(super) const TRIMS: bool = cfg!(all(any(miri, test), not(memslab_asan_poison)));

/// One arena's memory: `len()` bytes at `base()`.
pub(super) struct Memory {
  /// The allocation's start, held raw and never as a `Box` or a `Vec`, whose
  /// moves would assert uniqueness over every slot (§3.1).
  base: NonNull<u8>,
  /// The allocation's layout, which it is freed with.
  extent: Layout,
}

impl Memory {
  /// Memory for an arena of `wanted.size()` bytes that starts at a multiple of
  /// `wanted.align()`. `None` when the allocator refuses it, and for no bytes.
  #[inline]
  pub(super) fn new(wanted: Layout) -> Option<Memory> {
    if wanted.size() == 0 {
      return None;
    }
    // SAFETY: U1. `wanted`'s size is above zero, tested above.
    let base = unsafe { alloc(wanted) };
    Some(Memory {
      base: NonNull::new(base)?,
      extent: wanted,
    })
  }

  /// The arena's start.
  #[inline]
  pub(super) fn base(&self) -> NonNull<u8> {
    self.base
  }

  /// The arena's length, in bytes.
  #[inline]
  pub(super) fn len(&self) -> usize {
    self.extent.size()
  }

  /// The unit of `discard`: the arena's alignment, which is one page of the
  /// host or more.
  #[inline]
  pub(super) fn page(&self) -> usize {
    self.extent.align()
  }

  /// Refuses: only a mapped arena can be locked.
  ///
  /// # Errors
  ///
  /// [`BuildError::LockUnsupported`], always.
  #[inline]
  pub(super) fn lock(&self, _needed: usize, _fault: ClassFault) -> Result<(), BuildError> {
    Err(BuildError::LockUnsupported)
  }

  /// Gives nothing back, and says so.
  ///
  /// # Safety
  ///
  /// Nothing refers to a byte of `pages`, offsets from `base()`, and nothing
  /// relies on what it holds.
  #[cfg(not(all(any(miri, test), not(memslab_asan_poison))))]
  #[inline]
  pub(super) unsafe fn discard(&self, _pages: Range<usize>) -> bool {
    false
  }

  /// Zeroes `pages`, offsets from `base()`, which is what `madvise` amounts to
  /// on a mapped arena. It refuses a range that is not whole pages of this
  /// arena, as `mapped.rs` does.
  ///
  /// # Safety
  ///
  /// Nothing refers to a byte of `pages`, and nothing relies on what it holds.
  #[cfg(all(any(miri, test), not(memslab_asan_poison)))]
  #[inline]
  pub(super) unsafe fn discard(&self, pages: Range<usize>) -> bool {
    let Some(len) = super::pages::checked_len(&pages, self.len(), self.page()) else {
      return false;
    };
    // SAFETY: U13a. `pages.start <= pages.end <= len()`, tested above, so this
    // lies inside the arena, or one past its end.
    let start = unsafe { self.base.add(pages.start) };
    // SAFETY: U16. `[start, start + len)` lies inside the arena, which is live
    // until `release`. The caller vouches that nothing refers to these bytes
    // or relies on them.
    unsafe { start.write_bytes(0, len) };
    true
  }

  /// Tells AddressSanitizer, in the build made for it, that no slot of the
  /// arena is out. The other tools know the allocator's memory by themselves.
  #[inline]
  pub(super) fn mark_new(&self) {
    #[cfg(memslab_asan_poison)]
    {
      // SAFETY: U12. `[base, base + len())` is this allocation, which is live.
      unsafe { crate::sanitize::poison(self.base, self.len()) };
    }
  }

  /// Frees the arena.
  ///
  /// # Safety
  ///
  /// It is called at most once, and nothing uses the arena's memory from then
  /// on.
  #[inline]
  pub(super) unsafe fn release(&self) {
    // SAFETY: U2. `base` came from `alloc(extent)` with this `extent` (U1). The
    // caller vouches that this is its one free, and that nothing uses the
    // memory any more.
    unsafe { dealloc(self.base.as_ptr(), self.extent) };
  }
}

#[cfg(test)]
mod tests;
