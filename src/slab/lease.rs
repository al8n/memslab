//! The lease core (design §3.4): [`PoolInner`], which a pool's handles and
//! leases share behind one `Rc`, and [`SlabLease`]'s window.
//!
//! # The capsule
//!
//! This module is a capsule (design §4). Only it builds a lease, through three
//! builders:
//! - `SlabLease::from_slot`, which is private to this module. Its two callers,
//!   `SlabLease::checkout_class` and `SlabLease::checkout_slot`, pop the `Slot`
//!   from `pool.arenas` themselves and pass that same pool, whose `Rc` the lease
//!   clones. So no caller can pair a `Slot` with another pool;
//! - `SlabLease::from_heap`, which takes a [`HeapParts`]: a heap buffer's raw
//!   parts, and the `Rc` of the pool that allocated for it. Only `heap_parts`
//!   makes one, and it is affine, so no caller can forge one or hand one
//!   buffer to two leases;
//! - the drop of the last share of a slot, in `shared.rs`, which puts together
//!   again what [`SlabLease::into_shared`] took apart.
//!
//! **U0, the ownership invariant.** While a lease lives, the bytes
//! `[base, base + cap)` are its alone, and they stay allocated:
//! - slab-backed: `base` and `cap` are the `Slot`'s pointer and length, set
//!   together by `from_slot`. `slab/arena.rs` promises that the pointer is
//!   valid for those bytes and that nothing else refers to them while the
//!   `Slot` exists. The `Slot` is unique: only `Arena::pop` makes one, and
//!   `Arenas::unshare` makes it again, it is affine, and I3 and I5 hold. The
//!   lease's `Rc` keeps alive the `PoolInner` whose `Arenas` own the slot's
//!   arena, and an arena with a `Slot` out is never freed (§3.3);
//! - heap-backed: `base` and `cap` are the raw parts of a `Vec<u8>` that
//!   `heap_parts` took from `Vec::into_raw_parts`, and that one `HeapParts`
//!   carried to this lease alone;
//! - detached: the lease touches no byte.
//!
//! **The window invariants,** which hold between calls:
//! - W1: `head <= end <= hwm <= cap`;
//! - W2: the window's bytes `[0, end)` are initialized;
//! - W3: U0 holds.
//!
//! Each `unsafe` operation sits in a block of its own, under W1, W2 and U0:
//! - U4a: `base.add(head)` and `base.add(end)`. `head <= end <= cap` (W1), so
//!   the result lies inside, or one past, the window's allocation (U0);
//! - U4: `from_raw_parts(base + head, end - head)`, in `data`. The bytes are
//!   initialized (W2), and `&self` excludes every `&mut` into the window;
//! - U5: the same range, mutable, in `data_mut`, under `&mut self`;
//! - U6: `from_raw_parts_mut::<MaybeUninit<u8>>(base + end, cap - end)`, in
//!   `spare_mut` and in what `fill_with` lends. `end <= cap` (W1), and
//!   `&mut self` makes it exclusive;
//! - U7: `ptr::copy(base + head, base, end - head)`, in `compact`. Both ranges
//!   lie inside `[0, cap)` (W1), the source is initialized (W2), and `copy`
//!   allows the overlap;
//! - U8: `from_raw_parts_mut::<MaybeUninit<u8>>(base, min(hwm, cap))`, then
//!   `zeroize`, in `wipe_if_asked`, which first refuses a detached lease, and
//!   the same over `[end, min(hwm, cap))` in `into_vec`, which holds a
//!   heap-backed lease. The range is clamped to `cap`, and the lease owns it;
//! - U9: `Vec::from_raw_parts(base, 0, cap)`, in `drop_cold` for a heap-backed
//!   lease, and `Vec::from_raw_parts(base, end, cap)` in `into_vec`. `base`
//!   and `cap` are the raw parts of a `Vec<u8>` not yet freed, which one
//!   `HeapParts` carried from `heap_parts` to this lease, and the lease is
//!   their one owner, until it sets its backing to detached. `[0, end)` is
//!   initialized (W2);
//! - U11: the exported contract of `unsafe fn commit`, whose caller vouches
//!   for the bytes it commits. The inherent `commit` holds no `unsafe` block;
//!   the trait's `commit`, which forwards to it, holds the one U11 block.
//!
//! Every field that these proofs read is private to this module (§4,
//! rule 1).
//!
//! # The writers
//!
//! Every writer of `head`, `end` or `hwm` keeps W1 and W2. The table is
//! complete: a method that writes them and is missing from it is a defect.
//!
//! | Writer | `head` | `end` | `hwm` | Why W2 holds |
//! |---|---|---|---|---|
//! | checkout (`from_slot`, `from_heap`) | 0 | 0 | 0 | The window is empty. |
//! | `commit(n)` (unsafe) | — | `+n`, with `n <= spare_len` | `max` | The caller vouches that `[end, end + n)` is initialized (U11). |
//! | `fill_with` | — | `+ret.len()`, only under `commit_ok` and the capacity re-check | `max` | `ret` was a live `&mut [u8]` over `[end, end + ret.len())`. |
//! | `extend_from_slice` | — | `+n`, with `n <= spare_len` | `max` | It wrote the bytes, through `write_copy_of_slice`. |
//! | `consume(n)` | `+n`, or 0 when it empties | the same, or 0 | — | The window shrinks or empties. |
//! | `compact` | 0 | `end - head` | — | It moved initialized bytes into `[0, end - head)` (U7). |
//! | `clear` | 0 | 0 | — | The window is empty. |
//! | `relocate`, with room | as `compact` | as `compact` | — | As `compact`. |
//! | `relocate`, to a new lease | — | — | — | It consumes the lease. The new lease is a checkout, filled by `extend_from_slice`. |
//! | `into_vec` (heap-backed) | — | — | — | It consumes the lease, and sets the backing to detached. |
//! | `into_shared` (slab-backed) | — | — | — | As `into_vec`. The window goes into the `SharedLease`, which never changes it. |
//! | the last share's drop | the shared one | the shared one | the shared one | It is the window that `into_shared` found, and nobody has written since. |
//! | `drop` | — | — | — | It wipes, then returns the memory. Nothing reads the lease afterwards. |
//!
//! No method lends `[0, head)` or `[head, end)` as `MaybeUninit`, so safe
//! code cannot de-initialize them.
//!
//! # The wipe
//!
//! When its pool has `zeroize_on_return`, a lease zeroes every byte it
//! committed, `[0, hwm)`, clamped to `cap`:
//! - on drop, the whole of `[0, hwm)`, before the slot returns to its arena or
//!   the heap buffer is freed;
//! - in `into_vec`, the stale tail `[end, hwm)` past the data it hands over;
//! - in a `relocate` that moves to a new lease, the old one, by its drop.
//!
//! It writes through `zeroize` on a `MaybeUninit<u8>` view, and reads no
//! byte. Bytes written into the spare capacity and never committed are not
//! covered: the spare lent to a `fill_with` whose closure returned `Err`,
//! returned a detached slice, or unwound; the bytes past the prefix that a
//! successful `fill_with` returned; and writes through `spare_mut` or
//! `as_mut_ptr` that no `commit` covered.
//!
//! # The canaries
//!
//! Cfgs that no shipped build sets each plant a defect here, which CI's memory
//! gates must report (`tests/canary.rs`):
//! - `memslab_canary_overread` and `memslab_canary_cross_slot`: `data()` on a
//!   full window also hands out the byte past it, through two more `unsafe`
//!   blocks;
//! - `memslab_canary_uninit`: `commit(n)` records `n + 1` bytes when the spare
//!   holds them, one more than its caller vouched for;
//! - `memslab_canary_reuse`: `give_back`, the one place a slot goes back,
//!   reads the slot's first byte after it pushed the slot back, which ASan
//!   reports once free slots are poisoned.

use core::{alloc::Layout, cell::Cell, fmt, mem, mem::MaybeUninit, ptr, ptr::NonNull, slice};
use std::{rc::Rc, vec::Vec};

use zeroize::Zeroize;

use super::{
  arena::{Arena, Arenas, Slot},
  pages::Trimmed,
  pool::{checkout_from, miss},
};
use crate::{
  AllocFailed, BuildError, CheckoutError, FillError, HeapFallback, LeaseError, MAX_CLASSES,
  NoSpace, Oversize, RelocateError, ResolvedConfig, SizeClass, SlotId, Underflow,
  traits::commit_ok,
};

mod shared;

pub use shared::SharedLease;

/// The `flags` bit for `zeroize_on_return`.
const ZEROIZE: u8 = 1;

/// The `flags` bit for arenas that are locked into memory.
const LOCKED: u8 = 2;

/// What a pool's handles and its leases share: the arenas, the settings, and
/// the fallback counters.
pub(crate) struct PoolInner {
  /// One arena per class. U0's proof reads them, so they are private to this
  /// module.
  arenas: Arenas,
  /// The slot alignment, in bytes.
  slot_align: usize,
  /// `ZEROIZE` and `LOCKED`, each if the pool was asked for it.
  flags: u8,
  /// What the pool does with a request its classes cannot serve.
  fallback: HeapFallback,
  /// The limit on one heap allocation, in bytes.
  max_heap_len: u32,
  /// Per class, the exhaustion fallbacks the heap served.
  exhausted: [Cell<u32>; MAX_CLASSES],
  /// The oversize requests the heap served.
  oversize: Cell<u32>,
}

impl PoolInner {
  /// The arenas and settings of `config`.
  #[inline]
  pub(crate) fn new(config: &ResolvedConfig) -> Result<PoolInner, BuildError> {
    let zeroize = if config.zeroize_on_return() {
      ZEROIZE
    } else {
      0
    };
    let locked = if config.lock() { LOCKED } else { 0 };
    Ok(PoolInner {
      arenas: Arenas::new(config)?,
      slot_align: config.slot_align(),
      flags: zeroize | locked,
      fallback: config.heap_fallback(),
      max_heap_len: config.max_heap_len(),
      exhausted: [const { Cell::new(0) }; MAX_CLASSES],
      oversize: Cell::new(0),
    })
  }

  /// The bytes that a pool of `config` takes: its arenas and their stacks, and
  /// the block of the `Rc` that its handles and leases share. It saturates.
  #[inline]
  pub(crate) fn footprint(config: &ResolvedConfig) -> usize {
    // The `Rc`'s block holds two counts before its value, laid out as in C.
    let block = Layout::new::<[usize; 2]>()
      .extend(Layout::new::<PoolInner>())
      .map_or(usize::MAX, |(block, _)| block.pad_to_align().size());
    Arenas::footprint(config).saturating_add(block)
  }

  /// The arenas.
  #[inline]
  pub(crate) fn arenas(&self) -> &Arenas {
    &self.arenas
  }

  /// Gives the memory of free slots back to the system, all but `keep` free
  /// slots of each class. A locked pool gives nothing back: the system would
  /// refuse every page of it.
  #[inline]
  pub(crate) fn trim(&self, keep: u16) -> Trimmed {
    if self.locked() {
      return Trimmed::default();
    }
    self.arenas.trim(keep)
  }

  /// The slot alignment, in bytes.
  #[inline]
  pub(crate) fn slot_align(&self) -> usize {
    self.slot_align
  }

  /// Whether the pool's leases wipe what they committed when they are
  /// returned.
  #[inline]
  pub(crate) fn zeroize_on_return(&self) -> bool {
    self.flags & ZEROIZE != 0
  }

  /// Whether the arenas are locked into memory.
  #[inline]
  pub(crate) fn locked(&self) -> bool {
    self.flags & LOCKED != 0
  }

  /// What the pool does with a request its classes cannot serve.
  #[inline]
  pub(crate) fn fallback(&self) -> HeapFallback {
    self.fallback
  }

  /// The limit on one heap allocation, in bytes.
  #[inline]
  pub(crate) fn max_heap_len(&self) -> u32 {
    self.max_heap_len
  }

  /// Counts one exhaustion fallback of `class` that the heap served.
  #[inline]
  pub(crate) fn count_fallback(&self, class: SizeClass) {
    if let Some(count) = self.exhausted.get(class.index()) {
      count.set(count.get().saturating_add(1));
    }
  }

  /// The exhaustion fallbacks of `class` that the heap served, saturating.
  #[inline]
  pub(crate) fn fallbacks(&self, class: SizeClass) -> u32 {
    self.exhausted.get(class.index()).map_or(0, Cell::get)
  }

  /// Counts one oversize request that the heap served.
  #[inline]
  pub(crate) fn count_oversize(&self) {
    self.oversize.set(self.oversize.get().saturating_add(1));
  }

  /// The oversize requests that the heap served, saturating.
  #[inline]
  pub(crate) fn oversize_fallbacks(&self) -> u32 {
    self.oversize.get()
  }
}

/// A lease from a [`LocalSlabPool`](crate::LocalSlabPool): a byte window over
/// one slot of a size class, or over a heap buffer when the pool's fallback
/// served the request.
///
/// The buffer holds the consumed prefix `[0, head)`, the data `[head, end)`
/// and the spare capacity `[end, cap)`, in that order. Its methods are those
/// of [`BufLease`](crate::BufLease), here as inherent methods, so a caller
/// needs no `use`.
///
/// Dropping it returns its memory at once: a slot goes back to its class, and
/// a heap buffer is freed. A lease keeps its pool's arenas alive, so it may
/// outlive every handle of its pool. It is neither `Send` nor `Sync`. Its
/// `Debug` prints the offsets, never a byte.
#[must_use = "dropping a lease returns its memory at once"]
pub struct SlabLease {
  /// The window's start: the `Slot`'s pointer, or the heap `Vec`'s.
  base: NonNull<u8>,
  /// Where the data starts: `head <= end` (W1).
  head: u32,
  /// Where the data ends and the spare capacity starts: `end <= hwm` (W1).
  end: u32,
  /// The capacity: the `Slot`'s length, or the heap `Vec`'s real capacity.
  cap: u32,
  /// The highest `end` so far, which bounds the wipe: `hwm <= cap` (W1).
  hwm: u32,
  /// What `Drop` gives back.
  backing: Backing,
  /// What keeps the arenas alive, and whose settings the lease follows: its
  /// `ZEROIZE` decides the wipe. It is declared last, so it drops after every
  /// other field.
  pool: Rc<PoolInner>,
}

/// What a lease's memory is, and so what `Drop` gives back.
enum Backing {
  /// A slot of the class, returned to its arena on drop.
  Slab(Slot, SizeClass),
  /// `base` and `cap` are the raw parts of a `Vec<u8>`, freed on drop.
  Heap,
  /// `into_vec` took the memory: drop touches no byte.
  Detached,
}

/// A heap buffer for one lease to take: the raw parts of a `Vec<u8>`, and the
/// pool that allocated for it.
///
/// Only [`heap_parts`] makes one, and only [`SlabLease::from_heap`] takes one.
/// It is affine, so no two leases can take one buffer. Dropping it instead
/// leaks the buffer, which is safe.
#[must_use = "a dropped `HeapParts` leaks its buffer"]
pub(crate) struct HeapParts {
  /// The buffer's start, from `Vec::into_raw_parts`.
  ptr: NonNull<u8>,
  /// The buffer's real capacity, which `Vec::from_raw_parts` needs exactly.
  cap: u32,
  /// The pool that allocated for the buffer, so the lease's pool is the one
  /// whose settings it was made under.
  pool: Rc<PoolInner>,
}

// 8 (base) + 16 (the offsets) + 24 (the backing) + 8 (the `Rc`) = 56, with no
// padding, and `base`'s niche keeps the `Option` the same size (§3.4).
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<SlabLease>() == 56 && size_of::<Option<SlabLease>>() == 56);

impl SlabLease {
  /// `checkout_class`: a lease over a slot popped from `class`'s arena of
  /// `pool`, or the miss handler's heap lease or refusal.
  ///
  /// Both arms build the lease here, from scalars, so the hit path never
  /// joins the cold one through memory: the miss handler returns a buffer's
  /// parts, not a lease.
  ///
  /// # Errors
  ///
  /// What the miss handler refuses: [`CheckoutError::NoSuchClass`],
  /// [`CheckoutError::Exhausted`] or [`CheckoutError::Alloc`].
  #[inline]
  pub(crate) fn checkout_class(
    pool: &Rc<PoolInner>,
    class: SizeClass,
  ) -> Result<SlabLease, CheckoutError> {
    match pool.arenas.get(class).and_then(Arena::pop) {
      Some(slot) => Ok(Self::from_slot(pool, slot, class)),
      None => miss(pool, class).map(Self::from_heap),
    }
  }

  /// `checkout_slot`: a lease over a slot popped from `class`'s arena of
  /// `pool`, or `None` when the pool has no such class or no slot of it is
  /// free. It asks nothing of the miss handler, and so of the fallback.
  #[inline]
  pub(crate) fn checkout_slot(pool: &Rc<PoolInner>, class: SizeClass) -> Option<SlabLease> {
    let slot = pool.arenas.get(class)?.pop()?;
    Some(Self::from_slot(pool, slot, class))
  }

  /// A lease over `slot`, which `class`'s arena of `pool` popped, with an
  /// empty window.
  ///
  /// It is private to this capsule, and its callers pass the pool they popped
  /// `slot` from: this is where U0 pairs each `Slot` with its pool.
  #[inline]
  fn from_slot(pool: &Rc<PoolInner>, slot: Slot, class: SizeClass) -> SlabLease {
    SlabLease {
      // The window's extent comes with the pointer, from the `Slot` that
      // `Arena::pop`'s proof made.
      base: slot.ptr(),
      head: 0,
      end: 0,
      cap: slot.len(),
      hwm: 0,
      backing: Backing::Slab(slot, class),
      pool: Rc::clone(pool),
    }
  }

  /// A heap-backed lease over `parts`, with an empty window.
  #[inline]
  pub(crate) fn from_heap(parts: HeapParts) -> SlabLease {
    SlabLease {
      base: parts.ptr,
      head: 0,
      end: 0,
      cap: parts.cap,
      hwm: 0,
      backing: Backing::Heap,
      pool: parts.pool,
    }
  }

  /// The buffer's capacity, in bytes: the consumed prefix, the data and the
  /// spare capacity together.
  #[inline]
  pub fn capacity(&self) -> usize {
    widen(self.cap)
  }

  /// The data's length, in bytes.
  #[inline]
  pub fn len(&self) -> usize {
    widen(self.end.saturating_sub(self.head))
  }

  /// Whether the window holds no data.
  #[inline]
  pub fn is_empty(&self) -> bool {
    self.end <= self.head
  }

  /// The spare capacity's length, in bytes: the most that one write can
  /// append.
  #[inline]
  pub fn spare_len(&self) -> usize {
    widen(self.cap.saturating_sub(self.end))
  }

  /// The data.
  #[inline]
  pub fn data(&self) -> &[u8] {
    #[cfg(any(memslab_canary_overread, memslab_canary_cross_slot))]
    if self.end == self.cap {
      return self.overread_canary();
    }
    let (Ok(head), Ok(len)) = (
      usize::try_from(self.head),
      usize::try_from(self.end.saturating_sub(self.head)),
    ) else {
      return &[];
    };
    // SAFETY: U4a. `head <= end <= cap` (W1), so `base + head` lies inside,
    // or one past, the window's allocation, which this lease owns (U0).
    let start = unsafe { self.base.add(head) };
    // SAFETY: U4. `[head, end)` lies inside `[0, cap)` (W1), within the
    // window's live allocation (U0), and is initialized (W2). `&self` excludes
    // every `&mut` into the window while the slice lives.
    unsafe { slice::from_raw_parts(start.as_ptr(), len) }
  }

  /// CANARY, under `memslab_canary_overread` or `memslab_canary_cross_slot`
  /// only: the data and the byte past the window.
  #[cfg(any(memslab_canary_overread, memslab_canary_cross_slot))]
  fn overread_canary(&self) -> &[u8] {
    let head = usize::try_from(self.head).unwrap_or(0);
    let len = usize::try_from(self.end.wrapping_sub(self.head))
      .unwrap_or(0)
      .wrapping_add(1);
    // SAFETY: CANARY — deliberately unsound; see tests/canary.rs
    let start = unsafe { self.base.add(head) };
    // SAFETY: CANARY — deliberately unsound; see tests/canary.rs
    unsafe { slice::from_raw_parts(start.as_ptr(), len) }
  }

  /// The data, writable in place.
  #[inline]
  pub fn data_mut(&mut self) -> &mut [u8] {
    let (Ok(head), Ok(len)) = (
      usize::try_from(self.head),
      usize::try_from(self.end.saturating_sub(self.head)),
    ) else {
      return Default::default();
    };
    // SAFETY: U4a. `head <= end <= cap` (W1), so `base + head` lies inside,
    // or one past, the window's allocation, which this lease owns (U0).
    let start = unsafe { self.base.add(head) };
    // SAFETY: U5. `[head, end)` lies inside `[0, cap)` (W1), within the
    // window's live allocation (U0), and is initialized (W2). `&mut self`
    // makes the slice the only reference into the window while it lives.
    unsafe { slice::from_raw_parts_mut(start.as_ptr(), len) }
  }

  /// The spare capacity, which may be uninitialized.
  ///
  /// Bytes written here become data only through [`commit`](Self::commit).
  #[inline]
  pub fn spare_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    let (Ok(end), Ok(len)) = (
      usize::try_from(self.end),
      usize::try_from(self.cap.saturating_sub(self.end)),
    ) else {
      return Default::default();
    };
    // SAFETY: U4a. `end <= cap` (W1), so `base + end` lies inside, or one
    // past, the window's allocation, which this lease owns (U0).
    let start = unsafe { self.base.add(end) };
    // SAFETY: U6. `[end, cap)` lies inside the window's live allocation (U0).
    // `MaybeUninit<u8>` needs no initialized byte, and `&mut self` makes the
    // slice the only reference into the window while it lives.
    unsafe { slice::from_raw_parts_mut(start.as_ptr().cast::<MaybeUninit<u8>>(), len) }
  }

  /// Appends the first `n` bytes of the spare capacity to the data, for a
  /// writer that reports only a count, such as `recv`.
  ///
  /// # Errors
  ///
  /// [`LeaseError::NoSpace`] when `n` is above [`spare_len`](Self::spare_len).
  ///
  /// # Safety
  ///
  /// The first `n` bytes of the current spare capacity, `[end, end + n)`, must
  /// be initialized. An `n` beyond the spare is refused with `NoSpace`, and
  /// nothing changes.
  #[inline]
  pub unsafe fn commit(&mut self, n: usize) -> Result<(), LeaseError> {
    let Some(end) = self.grown_end(n) else {
      return Err(LeaseError::NoSpace(NoSpace::new(n, self.spare_len())));
    };
    // CANARY, under `memslab_canary_uninit` only: one byte more than the
    // caller vouched for, when the spare holds it; see tests/canary.rs.
    #[cfg(memslab_canary_uninit)]
    let end = if end < self.cap {
      end.wrapping_add(1)
    } else {
      end
    };
    // W2 holds: `[end, end + n)` is the first `n` bytes of the spare, which
    // the caller vouches are initialized (U11).
    self.end = end;
    self.hwm = self.hwm.max(end);
    Ok(())
  }

  /// Lends the spare capacity to `f`, and appends to the data the prefix of
  /// it that `f` returns, initialized. Returns how many bytes it appended.
  ///
  /// It commits `ret.len()` only if `ret.as_ptr() == spare_start` and
  /// `ret.len() <= spare_len`, both captured before `f` runs.
  ///
  /// # Errors
  ///
  /// [`FillError::Inner`] with the error `f` returned, and
  /// [`FillError::Detached`] when the slice it returned fails the test above.
  /// Neither commits a byte, and neither does an `f` that unwinds.
  #[inline]
  pub fn fill_with<E, F>(&mut self, f: F) -> Result<usize, FillError<E>>
  where
    F: for<'a> FnOnce(&'a mut [MaybeUninit<u8>]) -> Result<&'a mut [u8], E>,
  {
    let spare = self.spare_mut();
    // Captured before `f` runs, so the test compares the slice `f` returns
    // with the spare it was lent, which `f` cannot move.
    let spare_start = spare.as_ptr().cast::<u8>();
    let spare_len = spare.len();
    let (ret_start, ret_len) = match f(spare) {
      Ok(ret) => (ret.as_ptr(), ret.len()),
      Err(error) => return Err(FillError::Inner(error)),
    };
    if !commit_ok(spare_start, spare_len, ret_start, ret_len) {
      return Err(FillError::Detached);
    }
    // The capacity re-check. It is unreachable while `commit_ok` holds, since
    // then `ret_len <= spare_len == cap - end`; `end` takes its bound from
    // this check, not from the predicate alone.
    let Some(end) = self.grown_end(ret_len) else {
      return Err(FillError::Detached);
    };
    // W2 holds: the slice `f` returned started at byte `end` of this window
    // and held `ret_len` bytes, no more than the spare, so it covered exactly
    // `[end, end + ret_len)`. It was a live `&mut [u8]`, and a `&mut [u8]`
    // points at initialized bytes.
    self.end = end;
    self.hwm = self.hwm.max(end);
    Ok(ret_len)
  }

  /// Appends a copy of `src` to the data.
  ///
  /// # Errors
  ///
  /// [`LeaseError::NoSpace`] when `src` is longer than
  /// [`spare_len`](Self::spare_len).
  #[inline]
  pub fn extend_from_slice(&mut self, src: &[u8]) -> Result<(), LeaseError> {
    let n = src.len();
    let Some(end) = self.grown_end(n) else {
      return Err(LeaseError::NoSpace(NoSpace::new(n, self.spare_len())));
    };
    // Unreachable refusal: `n` fits the spare, checked above.
    let Some(dst) = self.spare_mut().get_mut(..n) else {
      return Err(LeaseError::NoSpace(NoSpace::new(n, self.spare_len())));
    };
    dst.write_copy_of_slice(src);
    self.end = end;
    self.hwm = self.hwm.max(end);
    Ok(())
  }

  /// Drops the first `n` bytes of the data by moving `head` right, without
  /// touching a byte. When the data empties, the window rewinds to the start
  /// of the buffer, so the whole capacity is spare again.
  ///
  /// # Errors
  ///
  /// [`LeaseError::Underflow`] when `n` is above [`len`](Self::len).
  #[inline]
  pub fn consume(&mut self, n: usize) -> Result<(), LeaseError> {
    let len = self.end.saturating_sub(self.head);
    // The conversion refuses, never truncates, so a length above `u32::MAX`
    // is refused whole.
    let Some(count) = u32::try_from(n).ok().filter(|&count| count <= len) else {
      return Err(LeaseError::Underflow(Underflow::new(n, widen(len))));
    };
    if count == len {
      self.head = 0;
      self.end = 0;
      return Ok(());
    }
    // `count < len == end - head`, so `head + count < end`, which cannot
    // overflow.
    match self.head.checked_add(count) {
      Some(head) => {
        self.head = head;
        Ok(())
      }
      None => Err(LeaseError::Underflow(Underflow::new(n, widen(len)))),
    }
  }

  /// Moves the data to the start of the buffer, so the consumed prefix
  /// becomes spare capacity.
  #[inline]
  pub fn compact(&mut self) {
    let head = self.head;
    if head == 0 {
      return;
    }
    let len = self.end.saturating_sub(head);
    let (Ok(from), Ok(count)) = (usize::try_from(head), usize::try_from(len)) else {
      return;
    };
    // SAFETY: U4a. `head <= end <= cap` (W1), so `base + head` lies inside,
    // or one past, the window's allocation, which this lease owns (U0).
    let src = unsafe { self.base.add(from) };
    // SAFETY: U7. The source `[head, end)` and the destination
    // `[0, end - head)` both lie inside `[0, cap)` (W1), within the window's
    // live allocation (U0), which `&mut self` holds alone. The source is
    // initialized (W2), and `copy` allows the two ranges to overlap.
    unsafe { ptr::copy(src.as_ptr(), self.base.as_ptr(), count) };
    self.end = len;
    self.head = 0;
  }

  /// Empties the window.
  #[inline]
  pub fn clear(&mut self) {
    self.head = 0;
    self.end = 0;
  }

  /// The lease's size class and slot, or `None` for a heap-backed lease.
  #[inline]
  pub fn slot(&self) -> Option<(SizeClass, SlotId)> {
    match &self.backing {
      Backing::Slab(slot, class) => Some((*class, slot.id())),
      Backing::Heap | Backing::Detached => None,
    }
  }

  /// Whether the lease is backed by a heap buffer, not by a slot. A heap
  /// buffer is aligned for a `Vec<u8>`, not to the pool's slot alignment.
  #[inline]
  pub fn is_heap(&self) -> bool {
    matches!(self.backing, Backing::Heap)
  }

  /// The start of the buffer: the slot's first byte, or the heap buffer's.
  ///
  /// It is not the data's start, which is `head` bytes later. It stays the
  /// same across `consume`, `compact` and moves of the lease.
  #[inline]
  pub fn as_ptr(&self) -> *const u8 {
    self.base.as_ptr().cast_const()
  }

  /// The start of the buffer, for writing: the slot's first byte, or the heap
  /// buffer's.
  ///
  /// It is not the data's start, which is `head` bytes later. Bytes written
  /// through it into the spare capacity become data only through
  /// [`commit`](Self::commit).
  #[inline]
  pub fn as_mut_ptr(&mut self) -> *mut u8 {
    self.base.as_ptr()
  }

  /// Moves the data into a lease with at least `max(min_len, len())`
  /// capacity.
  ///
  /// - With the room already, it compacts and returns this lease, in place.
  /// - Otherwise it checks out a lease of at least that capacity from the
  ///   same pool, under the pool's fallback rule: a larger class, or the heap.
  ///   It copies the data to that lease's start, and returns it. This lease
  ///   then drops: it wipes, if its pool asks, and its memory returns.
  ///
  /// # Errors
  ///
  /// A [`RelocateError`] that holds this lease, untouched, and the reason the
  /// checkout was refused.
  #[inline]
  pub fn relocate(mut self, min_len: usize) -> Result<SlabLease, RelocateError<SlabLease>> {
    let needed = min_len.max(self.len());
    if needed <= self.capacity() {
      self.compact();
      return Ok(self);
    }
    let mut moved = match checkout_from(&self.pool, needed) {
      Ok(moved) => moved,
      Err(error) => return Err(RelocateError::new(error, self)),
    };
    // Unreachable refusal: `moved` has at least `needed >= len()` bytes of
    // spare capacity.
    if moved.extend_from_slice(self.data()).is_err() {
      let error = CheckoutError::Alloc(AllocFailed::new(needed));
      return Err(RelocateError::new(error, self));
    }
    // The old lease's drop wipes `[0, hwm)` when asked to, then returns its
    // memory.
    drop(self);
    Ok(moved)
  }

  /// The data as a `Vec<u8>`, with no copy, from a heap-backed lease: it
  /// compacts, then hands the buffer over.
  ///
  /// A lease that wipes on return first zeroes the stale bytes past the data,
  /// `[len, hwm)`, which would otherwise travel with the buffer.
  ///
  /// The hand-off idiom `lease.into_vec().or_else(|lease| lease.to_vec())`
  /// copies only a slab-backed lease, whose slot then returns at once.
  ///
  /// # Errors
  ///
  /// This lease, untouched, when it is slab-backed.
  #[inline]
  pub fn into_vec(mut self) -> Result<Vec<u8>, SlabLease> {
    if !matches!(self.backing, Backing::Heap) {
      return Err(self);
    }
    let Ok(cap) = usize::try_from(self.cap) else {
      return Err(self);
    };
    self.compact();
    if self.pool.zeroize_on_return() {
      // Clamped to the window, which W1 makes a no-op.
      let stale = self.hwm.min(self.cap).saturating_sub(self.end);
      if let (Ok(end), Ok(stale)) = (usize::try_from(self.end), usize::try_from(stale)) {
        // SAFETY: U4a. `end <= cap` (W1), so `base + end` lies inside, or one
        // past, the window's allocation, which this lease owns (U0).
        let start = unsafe { self.base.add(end) };
        // SAFETY: U8. `[end, min(hwm, cap))` lies inside the window's live
        // allocation (U0), and `into_vec` owns the lease. `MaybeUninit<u8>`
        // needs no initialized byte, and `zeroize` reads none.
        let tail =
          unsafe { slice::from_raw_parts_mut(start.as_ptr().cast::<MaybeUninit<u8>>(), stale) };
        tail.zeroize();
      }
    }
    // Unreachable refusal: `end <= cap`, which fits a `usize`.
    let Ok(end) = usize::try_from(self.end) else {
      return Err(self);
    };
    self.backing = Backing::Detached;
    // SAFETY: U9. `base` and `cap` are the pointer and the capacity of a
    // `Vec<u8>`, from `into_raw_parts` in `heap_parts`, not yet freed. This
    // lease was their one owner, and its backing is now detached, so its drop
    // touches no byte. `[0, end)` is initialized (W2), and `end <= cap` (W1).
    Ok(unsafe { Vec::from_raw_parts(self.base.as_ptr(), end, cap) })
  }

  /// A copy of the data, in a new `Vec<u8>` of exactly its length. The lease
  /// is unchanged.
  ///
  /// # Errors
  ///
  /// [`CheckoutError::Alloc`] when the allocator refuses the copy.
  #[inline]
  pub fn to_vec(&self) -> Result<Vec<u8>, CheckoutError> {
    let data = self.data();
    let mut copy = Vec::new();
    if copy.try_reserve_exact(data.len()).is_err() {
      return Err(CheckoutError::Alloc(AllocFailed::new(data.len())));
    }
    // The capacity is reserved, so this does not allocate. The guard states
    // it in the terms of `extend_from_slice`'s own growth test, the spare
    // capacity against the length, so the optimizer drops the growth path.
    if copy.capacity().wrapping_sub(copy.len()) < data.len() {
      return Err(CheckoutError::Alloc(AllocFailed::new(data.len())));
    }
    copy.extend_from_slice(data);
    Ok(copy)
  }

  /// `end + n`, when `n` fits the spare capacity, `[end, cap)`. Compared in
  /// `u32`, after a conversion that refuses rather than truncates, so a length
  /// above `u32::MAX` never fits.
  #[inline]
  fn grown_end(&self, n: usize) -> Option<u32> {
    let n = u32::try_from(n).ok()?;
    if n > self.cap.saturating_sub(self.end) {
      return None;
    }
    self.end.checked_add(n)
  }
}

impl Drop for SlabLease {
  #[inline]
  fn drop(&mut self) {
    // The common return, inline: a slot, and no wipe. Every other return is
    // cold.
    if matches!(self.backing, Backing::Slab(..)) && !self.pool.zeroize_on_return() {
      self.give_back();
    } else {
      self.drop_cold();
    }
  }
}

impl SlabLease {
  /// Returns a slab-backed lease's slot to its arena, and leaves any other
  /// backing alone. The one place a slot goes back.
  ///
  /// It reads the class in place, so the class's type tells the arena lookup
  /// that the index is in range, then takes the `Slot` out of the backing,
  /// which becomes detached, then pushes it.
  #[inline]
  fn give_back(&mut self) {
    let Backing::Slab(_, class) = self.backing else {
      return;
    };
    let Backing::Slab(slot, _) = mem::replace(&mut self.backing, Backing::Detached) else {
      return;
    };
    #[cfg(memslab_canary_reuse)]
    let first = slot.ptr();
    if let Some(arena) = self.pool.arenas.get(class) {
      arena.push(slot);
    }
    // CANARY, under `memslab_canary_reuse` only: a read of the slot after its
    // push, which poisoned it under `memslab_asan_poison`.
    #[cfg(memslab_canary_reuse)]
    {
      // SAFETY: CANARY — deliberately unsound; see tests/canary.rs
      let _ = unsafe { first.cast::<MaybeUninit<u8>>().as_ptr().read_volatile() };
    }
  }

  /// Every return but the common one: the wipe, when the pool asks for it,
  /// before the memory goes; then the slot back to its arena, or the heap
  /// buffer freed. A detached lease touches no byte.
  #[cold]
  #[inline]
  fn drop_cold(&mut self) {
    self.wipe_if_asked();
    match self.backing {
      Backing::Slab(..) => self.give_back(),
      Backing::Heap => {
        self.backing = Backing::Detached;
        // A capacity that a `usize` cannot hold leaks the buffer, which is
        // safe. It cannot happen: it came from a `Vec`.
        if let Ok(cap) = usize::try_from(self.cap) {
          // SAFETY: U9. `base` and `cap` are the pointer and the capacity of
          // a `Vec<u8>`, from `into_raw_parts` in `heap_parts`, and this lease
          // is their one owner: the backing is now detached, so nothing frees
          // them again. A length of 0 claims no initialized byte.
          drop(unsafe { Vec::from_raw_parts(self.base.as_ptr(), 0, cap) });
        }
      }
      Backing::Detached => {}
    }
  }

  /// Wipes the bytes the lease committed, `[0, min(hwm, cap))`, when its pool
  /// asks for that and the lease still owns its memory.
  #[inline]
  fn wipe_if_asked(&mut self) {
    // A detached lease owns no byte: `into_vec` handed its buffer over.
    if matches!(self.backing, Backing::Detached) || !self.pool.zeroize_on_return() {
      return;
    }
    // Clamped to the window, which W1 makes a no-op: were `hwm` ever past
    // `cap`, the wipe would still cover every byte the lease owns.
    if let Ok(len) = usize::try_from(self.hwm.min(self.cap)) {
      // SAFETY: U8. The backing is a slot or a heap buffer, tested above, so
      // `[base, base + cap)` is the window's live allocation, which this lease
      // owns alone (U0), and `[0, min(hwm, cap))` lies inside it. `&mut self`
      // makes the slice the only reference into it. `MaybeUninit<u8>` needs no
      // initialized byte, and `zeroize` reads none.
      let committed =
        unsafe { slice::from_raw_parts_mut(self.base.as_ptr().cast::<MaybeUninit<u8>>(), len) };
      committed.zeroize();
    }
  }
}

impl fmt::Debug for SlabLease {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let backing = match self.backing {
      Backing::Slab(..) => "slab",
      Backing::Heap => "heap",
      Backing::Detached => "detached",
    };
    f.debug_struct("SlabLease")
      .field("backing", &backing)
      .field("slot", &self.slot())
      .field("head", &self.head)
      .field("end", &self.end)
      .field("cap", &self.cap)
      .field("hwm", &self.hwm)
      .field("zeroize", &self.pool.zeroize_on_return())
      .finish()
  }
}

impl crate::traits::sealed::Sealed for SlabLease {}

impl crate::BufLease for SlabLease {
  #[inline]
  fn capacity(&self) -> usize {
    SlabLease::capacity(self)
  }

  #[inline]
  fn len(&self) -> usize {
    SlabLease::len(self)
  }

  #[inline]
  fn is_empty(&self) -> bool {
    SlabLease::is_empty(self)
  }

  #[inline]
  fn spare_len(&self) -> usize {
    SlabLease::spare_len(self)
  }

  #[inline]
  fn data(&self) -> &[u8] {
    SlabLease::data(self)
  }

  #[inline]
  fn data_mut(&mut self) -> &mut [u8] {
    SlabLease::data_mut(self)
  }

  #[inline]
  fn spare_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    SlabLease::spare_mut(self)
  }

  #[inline]
  unsafe fn commit(&mut self, n: usize) -> Result<(), LeaseError> {
    // SAFETY: U11. The trait's contract for `commit` is the inherent one's,
    // word for word, and the caller upholds it.
    unsafe { SlabLease::commit(self, n) }
  }

  #[inline]
  fn fill_with<E, F>(&mut self, f: F) -> Result<usize, FillError<E>>
  where
    F: for<'a> FnOnce(&'a mut [MaybeUninit<u8>]) -> Result<&'a mut [u8], E>,
  {
    SlabLease::fill_with(self, f)
  }

  #[inline]
  fn extend_from_slice(&mut self, src: &[u8]) -> Result<(), LeaseError> {
    SlabLease::extend_from_slice(self, src)
  }

  #[inline]
  fn consume(&mut self, n: usize) -> Result<(), LeaseError> {
    SlabLease::consume(self, n)
  }

  #[inline]
  fn compact(&mut self) {
    SlabLease::compact(self);
  }

  #[inline]
  fn clear(&mut self) {
    SlabLease::clear(self);
  }

  #[inline]
  fn relocate(self, min_len: usize) -> Result<Self, RelocateError<Self>> {
    SlabLease::relocate(self, min_len)
  }
}

/// A heap buffer of at least `len` bytes, for one lease of `pool` to take.
///
/// # Errors
///
/// [`CheckoutError::Alloc`] when the allocator refuses, and
/// [`CheckoutError::Oversize`] when the buffer's capacity does not fit a `u32`.
#[inline]
pub(crate) fn heap_parts(pool: &Rc<PoolInner>, len: usize) -> Result<HeapParts, CheckoutError> {
  let mut buf = Vec::<u8>::new();
  if buf.try_reserve_exact(len).is_err() {
    return Err(CheckoutError::Alloc(AllocFailed::new(len)));
  }
  let Ok(cap) = u32::try_from(buf.capacity()) else {
    // `buf` drops here, and frees what it reserved.
    return Err(CheckoutError::Oversize(Oversize::new(len, widen(u32::MAX))));
  };
  let (ptr, _, _) = buf.into_raw_parts();
  let Some(ptr) = NonNull::new(ptr) else {
    // A `Vec`'s pointer is never null. Were it, the buffer would leak, which
    // is safe.
    return Err(CheckoutError::Alloc(AllocFailed::new(len)));
  };
  // The pool's `Rc` is cloned last, once the buffer exists.
  Ok(HeapParts {
    ptr,
    cap,
    pool: Rc::clone(pool),
  })
}

/// A `u32` length as a `usize`. One that a `usize` cannot hold is above every
/// length, so it reads as `usize::MAX`. Its result is reported, and never
/// reaches `unsafe`.
#[inline]
fn widen(n: u32) -> usize {
  usize::try_from(n).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests;
