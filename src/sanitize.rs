//! The AddressSanitizer poison calls (design §4, U12). This module exists
//! only under `--cfg memslab_asan_poison`, which CI's ASan run sets, and no
//! shipped build does.
//!
//! # The capsule
//!
//! U12 is its only `unsafe`: two calls into the ASan runtime, each in a block
//! of its own. `slab/arena.rs` poisons a whole arena when it is built and each
//! slot when it is pushed, and unpoisons a slot when it is popped, so an
//! access to a free slot is an ASan report.
//!
//! Each wrapper is an `unsafe fn`, whose caller vouches that the range lies
//! inside one live allocation. The runtime marks its shadow memory for the
//! range, and reads and writes no byte of the range itself.

use core::{ffi::c_void, ptr::NonNull};

unsafe extern "C" {
  /// Marks `[addr, addr + size)` unaddressable, so an access to it is
  /// reported.
  fn __asan_poison_memory_region(addr: *const c_void, size: usize);

  /// Marks `[addr, addr + size)` addressable again.
  fn __asan_unpoison_memory_region(addr: *const c_void, size: usize);
}

/// Poisons `[start, start + len)`.
///
/// # Safety
///
/// `[start, start + len)` lies inside one live allocation.
#[inline]
pub(crate) unsafe fn poison(start: NonNull<u8>, len: usize) {
  // SAFETY: U12. The caller vouches that the range lies inside one live
  // allocation, which is all the runtime requires.
  unsafe { __asan_poison_memory_region(start.as_ptr().cast_const().cast::<c_void>(), len) };
}

/// Unpoisons `[start, start + len)`.
///
/// # Safety
///
/// `[start, start + len)` lies inside one live allocation.
#[inline]
pub(crate) unsafe fn unpoison(start: NonNull<u8>, len: usize) {
  // SAFETY: U12. The caller vouches that the range lies inside one live
  // allocation, which is all the runtime requires.
  unsafe { __asan_unpoison_memory_region(start.as_ptr().cast_const().cast::<c_void>(), len) };
}
