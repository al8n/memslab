use core::alloc::Layout;

use super::{Memory, TRIMS};
use crate::{BuildError, ClassFault};

fn memory(size: usize, align: usize) -> Memory {
  Memory::new(Layout::from_size_align(size, align).unwrap()).unwrap()
}

#[test]
fn an_arena_is_one_allocation_of_what_was_asked_for() {
  let arena = memory(8192, 65_536);
  assert_eq!((arena.len(), arena.page()), (8192, 65_536));
  assert!(arena.base().addr().get().is_multiple_of(65_536));
  // SAFETY: nothing uses the arena after this, and it is released once.
  unsafe { arena.release() };
}

#[test]
fn no_bytes_are_refused() {
  assert!(Memory::new(Layout::from_size_align(0, 4096).unwrap()).is_none());
}

#[test]
fn a_lock_is_unsupported() {
  let arena = memory(4096, 4096);
  assert_eq!(
    arena.lock(4096, ClassFault::new(0, 4096, 1)),
    Err(BuildError::LockUnsupported)
  );
  // SAFETY: nothing uses the arena after this, and it is released once.
  unsafe { arena.release() };
}

/// The stand-in for `madvise` keeps to the same ranges, so what the tests and
/// miri see of a trim here is what a mapped arena would do.
#[test]
fn discard_takes_whole_pages_only() {
  let arena = memory(4 * 4096, 4096);
  // SAFETY: the arena is live and writable for `len()` bytes.
  unsafe { arena.base().write_bytes(0xA5, arena.len()) };
  for refused in [0..4095, 0..4097, 1..4096, 0..5 * 4096] {
    // SAFETY: nothing refers to the arena.
    let gone = unsafe { arena.discard(refused.clone()) };
    assert!(!gone, "{refused:?}");
  }
  // SAFETY: nothing refers to the arena.
  let gone = unsafe { arena.discard(4096..3 * 4096) };
  assert_eq!(gone, TRIMS);
  // SAFETY: the arena is live, and every byte of it was written.
  let bytes = unsafe { core::slice::from_raw_parts(arena.base().as_ptr(), arena.len()) };
  let want = if TRIMS { 0 } else { 0xA5 };
  for (block, want) in bytes.chunks(4096).zip([0xA5, want, want, 0xA5]) {
    assert_eq!(block, [want; 4096]);
  }
  // SAFETY: nothing uses the arena after this, and it is released once.
  unsafe { arena.release() };
}
