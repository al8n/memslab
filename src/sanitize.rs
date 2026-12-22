//! What the pool tells the memory tool it runs under (design §4, U12 and
//! U19). This module exists only under the cfgs of CI's tool runs, one for
//! each tool, and no shipped build sets them. A crate that runs a tool over
//! its own use of a pool sets the tool's cfg too: without it, the tool takes
//! every byte of a mapped arena for initialized and in bounds.
//!
//! | cfg | Tool | What it is told |
//! |---|---|---|
//! | `memslab_asan_poison` | AddressSanitizer | A free slot, and the guard page behind a mapped arena, are out of bounds. |
//! | `memslab_msan` | MemorySanitizer | A new mapped arena is uninitialized. |
//! | `memslab_memcheck` | Valgrind's memcheck, on x86_64 | The same. |
//!
//! # The capsule
//!
//! Its only `unsafe` is U12, the calls into the ASan runtime, and U19, the
//! calls into the MSan runtime and the client request to memcheck, each in a
//! block of its own. `slab/mapped.rs` and `slab/allocated.rs` mark an arena
//! when it is new, and `mapped.rs` takes the marks away before it unmaps one.
//! `slab/arena.rs` poisons each slot when it is pushed, and unpoisons it when
//! it is popped, so an access to a free slot is an ASan report.
//!
//! Each wrapper is an `unsafe fn`, whose caller vouches that the range lies
//! inside one live allocation. A tool marks its shadow memory for the range,
//! and reads and writes no byte of the range itself.

#[cfg(any(memslab_asan_poison, memslab_msan))]
use core::ffi::c_void;
use core::ptr::NonNull;

#[cfg(memslab_asan_poison)]
unsafe extern "C" {
  /// Marks `[addr, addr + size)` unaddressable, so an access to it is
  /// reported.
  fn __asan_poison_memory_region(addr: *const c_void, size: usize);

  /// Marks `[addr, addr + size)` addressable again.
  fn __asan_unpoison_memory_region(addr: *const c_void, size: usize);
}

#[cfg(memslab_msan)]
unsafe extern "C" {
  /// Marks `[data, data + size)` uninitialized, and records this call as where
  /// that comes from: made for allocators.
  fn __msan_allocated_memory(data: *const c_void, size: usize);

  /// Marks `[addr, addr + size)` initialized.
  fn __msan_unpoison(addr: *const c_void, size: usize);
}

/// Poisons `[start, start + len)`.
///
/// # Safety
///
/// `[start, start + len)` lies inside one live allocation.
#[cfg(memslab_asan_poison)]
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
#[cfg(memslab_asan_poison)]
#[inline]
pub(crate) unsafe fn unpoison(start: NonNull<u8>, len: usize) {
  // SAFETY: U12. The caller vouches that the range lies inside one live
  // allocation, which is all the runtime requires.
  unsafe { __asan_unpoison_memory_region(start.as_ptr().cast_const().cast::<c_void>(), len) };
}

/// Marks `[start, start + len)` uninitialized for MSan.
///
/// # Safety
///
/// `[start, start + len)` lies inside one live allocation.
#[cfg(memslab_msan)]
#[inline]
pub(crate) unsafe fn mark_uninit(start: NonNull<u8>, len: usize) {
  // SAFETY: U19. The caller vouches that the range lies inside one live
  // allocation, which is all the runtime requires.
  unsafe { __msan_allocated_memory(start.as_ptr().cast_const().cast::<c_void>(), len) };
}

/// Marks `[start, start + len)` initialized for MSan.
///
/// # Safety
///
/// `[start, start + len)` lies inside one live allocation.
#[cfg(memslab_msan)]
#[inline]
pub(crate) unsafe fn mark_init(start: NonNull<u8>, len: usize) {
  // SAFETY: U19. The caller vouches that the range lies inside one live
  // allocation, which is all the runtime requires.
  unsafe { __msan_unpoison(start.as_ptr().cast_const().cast::<c_void>(), len) };
}

/// Marks `[start, start + len)` addressable and uninitialized for memcheck.
/// Without Valgrind it does nothing.
///
/// It is `VALGRIND_MAKE_MEM_UNDEFINED` of Valgrind's `memcheck.h`, which has no
/// form but a C macro. Valgrind sees an unmap by itself, so nothing takes the
/// mark away.
///
/// # Safety
///
/// `[start, start + len)` lies inside one live allocation.
#[cfg(memslab_memcheck)]
#[inline]
pub(crate) unsafe fn mark_uninit(start: NonNull<u8>, len: usize) {
  /// `VG_USERREQ__MAKE_MEM_UNDEFINED`: the tool's letters, `M` and `C`, and 1.
  const MAKE_MEM_UNDEFINED: usize = 0x4d43_0001;
  // The request, and the five arguments that every request has.
  let request = [MAKE_MEM_UNDEFINED, start.addr().get(), len, 0, 0, 0];
  // SAFETY: U19. The sequence of `valgrind.h` for x86_64. The four rotations
  // of `rdi` add up to 128 bits, so they leave it as it was, and the exchange
  // changes nothing: a processor runs all five as no-ops, but for the flags.
  // Valgrind knows them, reads the six words at `rax`, marks its own shadow of
  // the range, and answers in `rdx`.
  unsafe {
    core::arch::asm!(
      "rol rdi, 3",
      "rol rdi, 13",
      "rol rdi, 61",
      "rol rdi, 51",
      "xchg rbx, rbx",
      in("rax") request.as_ptr(),
      inout("rdx") 0_usize => _,
      options(nostack),
    );
  }
}
