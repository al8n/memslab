//! A counting global allocator, for the allocation oracle.
//!
//! It forwards to `System`, and counts this thread's allocations, frees and
//! reallocations, and its live bytes, in `const`-initialized thread-locals that
//! hold no destructor, so it never allocates in its own path. Three test hooks ride on it. Each is
//! armed for the calling thread, and spent by the next call it governs:
//!
//! - `fail_nth_alloc(n)` lets `n` allocations or reallocations through, then
//!   refuses one; `fail_next_alloc` is `fail_nth_alloc(0)`;
//! - `bump_next` serves the next align-1 allocations back to back from a static
//!   arena, so a test can place one block right after another;
//! - `arm_probe` copies the first bytes of the next block that is freed.

use std::{
  alloc::{GlobalAlloc, Layout, System},
  cell::{Cell, UnsafeCell},
  mem::MaybeUninit,
  ptr,
  sync::atomic::{AtomicUsize, Ordering},
  thread::LocalKey,
};

/// The allocator: `#[global_allocator] static A: Counting = Counting;`.
pub struct Counting;

/// One thread's calls into the allocator.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
  pub allocs: u64,
  pub deallocs: u64,
  pub reallocs: u64,
}

/// The most bytes one probe copies.
const PROBE_LEN: usize = 16;

/// The bump arena's size: room for a 256-byte buffer and a 16-byte block.
const ARENA_LEN: usize = 1024;

/// The bump arena. `bump` hands out each of its bytes at most once, and a
/// block of it is never freed or grown.
struct Arena(UnsafeCell<[MaybeUninit<u8>; ARENA_LEN]>);

// SAFETY: the arena's bytes are reached only through the blocks `bump` hands
// out, and `NEXT` gives each block a range that no other block shares, so no
// two threads ever reach the same byte.
unsafe impl Sync for Arena {}

static ARENA: Arena = Arena(UnsafeCell::new([MaybeUninit::uninit(); ARENA_LEN]));

/// The arena's first byte that no block holds yet.
static NEXT: AtomicUsize = AtomicUsize::new(0);

thread_local! {
  static ALLOCS: Cell<u64> = const { Cell::new(0) };
  static DEALLOCS: Cell<u64> = const { Cell::new(0) };
  static REALLOCS: Cell<u64> = const { Cell::new(0) };
  static LIVE_BYTES: Cell<i64> = const { Cell::new(0) };
  static FAIL_AFTER: Cell<Option<u32>> = const { Cell::new(None) };
  static BUMP_LEFT: Cell<u32> = const { Cell::new(0) };
  static PROBE_ARMED: Cell<Option<usize>> = const { Cell::new(None) };
  static PROBE: Cell<Option<[u8; PROBE_LEN]>> = const { Cell::new(None) };
}

/// This thread's calls into the allocator while `f` runs, and what `f`
/// returned.
pub fn measure<R>(f: impl FnOnce() -> R) -> (R, Counts) {
  let before = counts();
  let result = f();
  let after = counts();
  let counts = Counts {
    allocs: after.allocs - before.allocs,
    deallocs: after.deallocs - before.deallocs,
    reallocs: after.reallocs - before.reallocs,
  };
  (result, counts)
}

/// The bytes this thread allocates while `f` runs, less those it frees, and
/// what `f` returned.
// Only `slab_memory` counts bytes; the other oracles share this file.
#[allow(dead_code)]
pub fn measure_bytes<R>(f: impl FnOnce() -> R) -> (R, i64) {
  let before = LIVE_BYTES.with(Cell::get);
  let result = f();
  (result, LIVE_BYTES.with(Cell::get) - before)
}

/// Makes the next allocation or reallocation on this thread fail: it returns
/// null, and is not counted.
pub fn fail_next_alloc() {
  fail_nth_alloc(0);
}

/// Lets the next `n` allocations or reallocations on this thread through, and
/// makes the one after them fail: it returns null, and is not counted.
pub fn fail_nth_alloc(n: u32) {
  FAIL_AFTER.with(|armed| armed.set(Some(n)));
}

/// Serves the next `blocks` align-1 allocations on this thread from the
/// arena, each one starting where the one before it ends.
// Only `alloc_oracle` places blocks; `slab_oracle` shares this file.
#[allow(dead_code)]
pub fn bump_next(blocks: u32) {
  BUMP_LEFT.with(|left| left.set(blocks));
}

/// Makes the next block this thread frees copy its first bytes for
/// `take_probe`: `len` of them, but at most 16 and at most the block's size.
///
/// # Safety
///
/// Those bytes of that block must be initialized, because the probe reads
/// them as `u8`.
pub unsafe fn arm_probe(len: usize) {
  PROBE_ARMED.with(|armed| armed.set(Some(len.min(PROBE_LEN))));
}

/// What the last probe copied, once; `None` if no armed probe has fired.
pub fn take_probe() -> Option<[u8; PROBE_LEN]> {
  PROBE.with(Cell::take)
}

fn counts() -> Counts {
  Counts {
    allocs: ALLOCS.with(Cell::get),
    deallocs: DEALLOCS.with(Cell::get),
    reallocs: REALLOCS.with(Cell::get),
  }
}

fn count(calls: &'static LocalKey<Cell<u64>>) {
  let _ = calls.try_with(|calls| calls.set(calls.get().wrapping_add(1)));
}

/// Counts `new` bytes that go live, and `old` that no longer are.
fn count_bytes(new: usize, old: usize) {
  let change = new as i64 - old as i64;
  let _ = LIVE_BYTES.try_with(|live| live.set(live.get().wrapping_add(change)));
}

/// Whether this call is to fail, which disarms the failure.
fn take_failure() -> bool {
  FAIL_AFTER
    .try_with(|armed| match armed.get() {
      Some(0) => {
        armed.set(None);
        true
      }
      Some(left) => {
        armed.set(Some(left - 1));
        false
      }
      None => false,
    })
    .unwrap_or(false)
}

/// A block of the arena for `layout`, if a bump is armed on this thread, the
/// layout is align 1, and the arena has room.
fn bump(layout: Layout) -> Option<*mut u8> {
  if layout.align() != 1 {
    return None;
  }
  let left = BUMP_LEFT.try_with(Cell::get).unwrap_or(0);
  if left == 0 {
    return None;
  }
  let start = NEXT.fetch_add(layout.size(), Ordering::Relaxed);
  if start.checked_add(layout.size())? > ARENA_LEN {
    return None;
  }
  let _ = BUMP_LEFT.try_with(|blocks| blocks.set(left - 1));
  Some(ARENA.0.get().cast::<u8>().wrapping_add(start))
}

/// Whether `block` is a block of the arena.
fn in_arena(block: *mut u8) -> bool {
  let base = ARENA.0.get().cast::<u8>().addr();
  (base..base + ARENA_LEN).contains(&block.addr())
}

/// Copies the first bytes of `block` for `take_probe`, if a probe is armed.
///
/// # Safety
///
/// `block` is live for `layout.size()` bytes, which `GlobalAlloc::dealloc`'s
/// caller vouches for.
unsafe fn probe(block: *mut u8, layout: Layout) {
  let Some(len) = PROBE_ARMED.try_with(Cell::take).ok().flatten() else {
    return;
  };
  let len = len.min(layout.size());
  let mut copy = [0_u8; PROBE_LEN];
  // SAFETY: `block` is live for `layout.size()` bytes, and `len` is at most
  // that and at most `copy`'s length. `arm_probe`'s caller vouched that these
  // bytes are initialized.
  unsafe { ptr::copy_nonoverlapping(block, copy.as_mut_ptr(), len) };
  let _ = PROBE.try_with(|probe| probe.set(Some(copy)));
}

// SAFETY: every block comes from `System`, under the caller's layout, or from
// the arena, where it is align 1 as its layout asks, `layout.size()` bytes
// long, and overlaps no other block. Only a block that `System` made is handed
// back to `System`; an arena block is never freed or grown. A refusal returns
// null and leaves the caller's block as it was.
unsafe impl GlobalAlloc for Counting {
  unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
    if take_failure() {
      return ptr::null_mut();
    }
    count(&ALLOCS);
    count_bytes(layout.size(), 0);
    if let Some(block) = bump(layout) {
      return block;
    }
    // SAFETY: the caller's contract for `alloc` is `System`'s.
    unsafe { System.alloc(layout) }
  }

  unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
    if take_failure() {
      return ptr::null_mut();
    }
    count(&ALLOCS);
    count_bytes(layout.size(), 0);
    // SAFETY: the caller's contract for `alloc_zeroed` is `System`'s.
    unsafe { System.alloc_zeroed(layout) }
  }

  unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
    // SAFETY: the caller vouches that `block` is live for `layout.size()`
    // bytes.
    unsafe { probe(block, layout) };
    count(&DEALLOCS);
    count_bytes(0, layout.size());
    if in_arena(block) {
      return;
    }
    // SAFETY: `block` is not an arena block, so `System` made it, under the
    // layout the caller passes back.
    unsafe { System.dealloc(block, layout) }
  }

  unsafe fn realloc(&self, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
    if take_failure() || in_arena(block) {
      return ptr::null_mut();
    }
    count(&REALLOCS);
    count_bytes(new_size, layout.size());
    // SAFETY: `block` is not an arena block, so `System` made it, under
    // `layout`. The rest of the caller's contract is `System`'s.
    unsafe { System.realloc(block, layout, new_size) }
  }
}
