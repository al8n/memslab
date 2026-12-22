//! Mapped memory for the arenas, which `std` has on Linux: each arena is
//! private anonymous memory of its own, with one page without access behind
//! it.
//!
//! ```text
//! start        base                         base + len()
//! |    head    |          the arena         |   guard   |    tail    |
//! | unmapped   |       read and write       | no access |  unmapped  |
//! ```
//!
//! A mapping starts on a page and no better. For an arena that asks for more,
//! `Memory::new` reserves more, and unmaps what lies before and behind. It
//! reserves without access and then opens the arena alone, so the guard page
//! is shut from the start, and the system never counts it as memory.
//!
//! # The capsule
//!
//! This module is a capsule (design §4). Each of its `unsafe` operations sits
//! in a block of its own:
//! - U13: `mmap_anonymous`, the reservation, in `Memory::new`;
//! - U13a: a pointer into the mapping: `start.add(head)` and `base.add(kept)`
//!   in `Memory::new`, and `base.add(pages.start)` in `Memory::discard`;
//! - U14: `munmap`, in `unmap`, for the head and the tail, for an arena that
//!   the system refused half way, and for a whole arena in `Memory::release`;
//! - U15: `mprotect`, which opens the arena, in `Memory::new`;
//! - U16: `madvise(MADV_DONTNEED)`, in `Memory::discard`;
//! - U17: `mlock`, in `Memory::lock`;
//! - U12 and U19, under CI's cfgs only: the calls into `sanitize.rs` that tell
//!   a memory tool about a new arena, and take it back before the arena is
//!   unmapped.
//!
//! Every field that these proofs read is private to this module (§4, rule 1).
//! `Memory` keeps the promises of `slab.rs`.
//!
//! An arena that cannot be unmapped, or that is never released, stays mapped:
//! a leak, which is safe.

use core::{alloc::Layout, ffi::c_void, ops::Range, ptr, ptr::NonNull};

use rustix::{
  io::Errno,
  mm::{self, Advice, MapFlags, MprotectFlags, ProtFlags},
  param::page_size,
  process::{Resource, getrlimit},
};

use super::pages::checked_len;
use crate::{BuildError, ClassFault, LockRefused};

/// Whether `trim` gives memory back.
pub(super) const TRIMS: bool = true;

/// One arena's memory: `len()` bytes at `base()`, and the guard page behind
/// them.
pub(super) struct Memory {
  /// The arena's start, inside a mapping that this value alone owns.
  base: NonNull<u8>,
  /// The arena's length in whole pages, and the size of a page as its
  /// alignment. The guard page is one more page.
  extent: Layout,
}

impl Memory {
  /// Memory for an arena of `wanted.size()` bytes that starts at a multiple of
  /// `wanted.align()`. `None` when the system refuses it.
  #[inline]
  pub(super) fn new(wanted: Layout) -> Option<Memory> {
    let page = page_size();
    // `Layout` refuses a page that is no power of two, which is what a failed
    // query reads as, and a length above `isize::MAX`.
    let extent = Layout::from_size_align(wanted.size(), page)
      .ok()?
      .pad_to_align();
    let align = wanted.align().max(page);
    // The most that can lie before the first multiple of `align`.
    let slack = align.checked_sub(page)?;
    let kept = extent.size().checked_add(page)?;
    let reserved = kept.checked_add(slack)?;
    // SAFETY: U13. The address is null, so the kernel chooses one where
    // nothing is mapped, and the reservation replaces nothing.
    let start = unsafe {
      mm::mmap_anonymous(
        ptr::null_mut(),
        reserved,
        ProtFlags::empty(),
        MapFlags::PRIVATE,
      )
    };
    let start = NonNull::new(start.ok()?.cast::<u8>())?;
    // The way from `start` up to the next multiple of `align`, a power of two.
    // `start` lies on a page, so `head` is whole pages, and at most `slack`.
    let head = start.addr().get().wrapping_neg() & align.wrapping_sub(1);
    // Unreachable refusal. It would leave the reservation behind, which is
    // safe.
    let tail = slack.checked_sub(head)?;
    // SAFETY: U13a. `head <= slack <= reserved`, so `start + head` lies inside
    // the reservation.
    let base = unsafe { start.add(head) };
    // SAFETY: U13a. `head + kept + tail == reserved`, so `base + kept` lies
    // inside the reservation, or one past its end.
    let behind = unsafe { base.add(kept) };
    // SAFETY: U14. `[start, start + head)` is the front of the reservation
    // that this call made, in whole pages, and nothing has used it.
    let no_head = unsafe { unmap(start, head) };
    // SAFETY: U14. `[behind, behind + tail)` is the end of the reservation, in
    // whole pages, and nothing has used it.
    let no_tail = unsafe { unmap(behind, tail) };
    // SAFETY: U15. `[base, base + extent.size())` lies inside the reservation,
    // between the head and the tail, in whole pages. Nothing refers to it.
    let opened = unsafe {
      mm::mprotect(
        base.as_ptr().cast::<c_void>(),
        extent.size(),
        MprotectFlags::READ | MprotectFlags::WRITE,
      )
    };
    let memory = Memory { base, extent };
    if no_head && no_tail && opened.is_ok() {
      return Some(memory);
    }
    // SAFETY: U14. The arena was made above, and nothing has used it. It is
    // released here alone, since it is not returned.
    unsafe { memory.release() };
    None
  }

  /// The arena's start.
  #[inline]
  pub(super) fn base(&self) -> NonNull<u8> {
    self.base
  }

  /// The arena's length, in bytes, without the guard page.
  #[inline]
  pub(super) fn len(&self) -> usize {
    self.extent.size()
  }

  /// The size of a page, in bytes: the unit of `discard`.
  #[inline]
  pub(super) fn page(&self) -> usize {
    self.extent.align()
  }

  /// The arena's length with the guard page. It does not wrap: `new` mapped
  /// that many bytes.
  #[inline]
  fn mapped_len(&self) -> usize {
    self.len().wrapping_add(self.page())
  }

  /// Keeps the arena in memory, which also faults in every page of it.
  ///
  /// # Errors
  ///
  /// [`BuildError::Lock`], with `needed`, the bytes that the whole pool locks,
  /// for `ENOMEM` and `EPERM`, the system's answers to a lock beyond the limit,
  /// and [`BuildError::Alloc`], with `fault`, for every other refusal, as when
  /// it has no memory for the pages.
  #[inline]
  pub(super) fn lock(&self, needed: usize, fault: ClassFault) -> Result<(), BuildError> {
    // SAFETY: U17. `[base, base + len())` is this arena, which stays mapped and
    // readable until `release`. Locking changes none of its bytes.
    let locked = unsafe { mm::mlock(self.base.as_ptr().cast::<c_void>(), self.len()) };
    match locked {
      Ok(()) => Ok(()),
      // The kernel's two answers to a lock beyond the limit.
      Err(Errno::NOMEM | Errno::PERM) => {
        let allowed = getrlimit(Resource::Memlock).current;
        Err(BuildError::Lock(LockRefused::new(needed, allowed)))
      }
      // Every other refusal, `EAGAIN` among them: the pages could not be had.
      Err(_) => Err(BuildError::Alloc(fault)),
    }
  }

  /// Gives the memory of `pages`, offsets from `base()`, back to the system.
  /// They read as zeroes afterwards, and take memory again when they are next
  /// written. It returns whether the system took them. It refuses a range that
  /// is not whole pages of this arena.
  ///
  /// After an error a part of `pages` may be gone all the same.
  ///
  /// # Safety
  ///
  /// Nothing refers to a byte of `pages`, and nothing relies on what it holds.
  #[inline]
  pub(super) unsafe fn discard(&self, pages: Range<usize>) -> bool {
    let Some(len) = checked_len(&pages, self.len(), self.page()) else {
      return false;
    };
    // SAFETY: U13a. `pages.start <= pages.end <= len()`, tested above, so this
    // lies inside the arena, or one past its end.
    let start = unsafe { self.base.add(pages.start) };
    // SAFETY: U16. `[start, start + len)` lies inside the arena, which is
    // mapped until `release`. Both its ends lie on a page, tested above, so the
    // kernel rounds nothing, and zeroes these bytes and no others. The caller
    // vouches that nothing refers to them or relies on them.
    unsafe { mm::madvise(start.as_ptr().cast::<c_void>(), len, Advice::LinuxDontNeed) }.is_ok()
  }

  /// Tells the memory tool of this build, if it has one, that the arena is
  /// new: no slot of it is out, and none of its bytes was written. The tools
  /// take mapped memory for initialized, and see nothing behind it.
  #[inline]
  pub(super) fn mark_new(&self) {
    #[cfg(memslab_asan_poison)]
    {
      // SAFETY: U12. The arena and its guard page are one live mapping.
      unsafe { crate::sanitize::poison(self.base, self.mapped_len()) };
    }
    #[cfg(any(memslab_msan, memslab_memcheck))]
    {
      // SAFETY: U19. `[base, base + len())` is this arena, which is mapped.
      unsafe { crate::sanitize::mark_uninit(self.base, self.len()) };
    }
  }

  /// Unmaps the arena and its guard page.
  ///
  /// # Safety
  ///
  /// It is called at most once, and nothing uses the arena's memory from then
  /// on.
  #[inline]
  pub(super) unsafe fn release(&self) {
    // The marks go first: whatever is mapped at these addresses next would
    // inherit them.
    #[cfg(memslab_asan_poison)]
    {
      // SAFETY: U12. The arena and its guard page are one live mapping.
      unsafe { crate::sanitize::unpoison(self.base, self.mapped_len()) };
    }
    #[cfg(memslab_msan)]
    {
      // SAFETY: U19. `[base, base + len())` is this arena, which is mapped.
      unsafe { crate::sanitize::mark_init(self.base, self.len()) };
    }
    // A refusal leaves the arena mapped, which is safe.
    //
    // SAFETY: U14. `new` mapped `[base, base + mapped_len())`, in whole pages,
    // and nothing has unmapped it: the caller calls this once. The caller
    // vouches that nothing uses it any more.
    let _ = unsafe { unmap(self.base, self.mapped_len()) };
  }
}

/// Unmaps `[start, start + len)`, and returns whether it is unmapped now. An
/// empty range always is.
///
/// # Safety
///
/// The range is whole pages of a mapping that this module made, and nothing
/// uses it from then on.
#[inline]
unsafe fn unmap(start: NonNull<u8>, len: usize) -> bool {
  if len == 0 {
    return true;
  }
  // SAFETY: U14. The caller vouches for the range, which is what `munmap` asks.
  unsafe { mm::munmap(start.as_ptr().cast::<c_void>(), len) }.is_ok()
}

#[cfg(test)]
mod tests;
