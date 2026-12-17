//! [`HeapBufPool`] and [`HeapLease`]: the safe baseline, one heap allocation
//! per checkout.
//!
//! # The capsule
//!
//! This module is a capsule (design §4). Without a canary cfg, it holds three
//! `unsafe` blocks:
//! - U10: `Vec::set_len`, in `commit`, and in `fill_with` behind `commit_ok`;
//! - U11: the trait's `commit`, which forwards to the inherent one. Both are
//!   `unsafe fn`s, whose caller vouches for the bytes they commit.
//!
//! # The window
//!
//! A lease is a `Vec<u8>` and two offsets. `end` is the `Vec`'s own length:
//! the data is `buf[head..]`, and the spare capacity is
//! `buf.spare_capacity_mut()`. Two invariants hold between calls:
//! - W1: `head <= end <= hwm <= cap`, where `cap` is the `Vec`'s capacity.
//! - W2: `[0, end)` is initialized. It is the `Vec`'s own invariant, which the
//!   two `set_len` sites keep.
//!
//! Every writer of `head`, `end` or `hwm`:
//!
//! | Writer | `head` | `end` | `hwm` | Why W2 holds |
//! |---|---|---|---|---|
//! | checkout | 0 | 0 | 0 | The window is empty. |
//! | `commit(n)` | — | `+n`, with `n <= spare_len` | `max` | The caller vouches for `[end, end + n)`. |
//! | `fill_with` | — | `+ret.len()`, only under `commit_ok` | `max` | `ret` was a live `&mut [u8]` over `[end, end + ret.len())`. |
//! | `extend_from_slice` | — | through `fill_with` | through `fill_with` | It copies `src` into the spare first. |
//! | `consume(n)` | `+n`, or 0 when it empties | the same, or 0 | — | The window shrinks or empties. |
//! | `compact` | 0 | `end - head` | — | It moves initialized bytes down. |
//! | `clear` | 0 | 0 | — | The window is empty. |
//! | `relocate`, with room | as `compact` | as `compact` | — | As `compact`. |
//! | `relocate`, in place | as `compact` | as `compact` | — | `try_reserve_exact` keeps `[0, end)`, then as `compact`. |
//! | `relocate`, to a new lease | 0 | `len()` | `len()` | The new lease is a checkout filled by `extend_from_slice`. |
//! | `into_vec` | 0 | 0 | 0 | It compacts, then hands the buffer over and keeps an empty one. |
//! | `drop`, with the wipe | stale | 0 | — | The window is empty, and nothing reads the lease afterwards. |
//!
//! The two `set_len` proofs read only `buf`, which is private to this module,
//! and `Vec`'s own invariants. Neither reads `head` or `hwm`: a wrong `head`
//! would show the wrong bytes through checked slicing, and a wrong `hwm` would
//! wipe too few, but neither can reach memory the lease does not own.
//!
//! # The wipe
//!
//! With `zeroize_on_return`, a lease zeroes every byte it committed,
//! `[0, hwm)`, and nothing more:
//! - on drop, the whole of `[0, hwm)`;
//! - in `into_vec`, the stale tail `[len, hwm)` past the data it hands over;
//! - in a `relocate` that moves to a new buffer, the old one, by its drop.
//!
//! It writes through `zeroize` on a `MaybeUninit<u8>` view of the buffer, so
//! it reads no byte and needs no `unsafe`. Bytes written into the spare
//! capacity and never committed are not covered.
//!
//! # The canaries
//!
//! Two cfgs that no shipped build sets each plant a defect here, which CI's
//! memory gates must report (`tests/canary.rs`):
//! - `memslab_canary_overread`: `data()` on a full window also hands out the
//!   byte past the buffer, through two more `unsafe` blocks;
//! - `memslab_canary_uninit`: `commit(n)` records `n + 1` bytes when the spare
//!   holds them, one more than its caller vouched for.

use core::{fmt, mem, mem::MaybeUninit};
use std::vec::Vec;

use zeroize::Zeroize;

use crate::{
  AllocFailed, CheckoutError, DEFAULT_MAX_HEAP_LEN, FillError, LeaseError, MIN_POOLED_LEN, NoSpace,
  Oversize, RelocateError, Underflow, traits::commit_ok,
};

/// The heap pool: each checkout is one allocation, freed when its lease drops.
///
/// It is the baseline the slab pool is measured against, and the pool for
/// work-stealing runtimes, whose futures need `Send` buffers: it and its
/// leases are `Send` and `Sync`.
#[derive(Clone)]
pub struct HeapBufPool {
  zeroize: bool,
  max_len: u32,
}

impl HeapBufPool {
  /// A pool that does not wipe, whose limit on one allocation is
  /// [`DEFAULT_MAX_HEAP_LEN`].
  #[inline]
  pub const fn new() -> Self {
    Self {
      zeroize: false,
      max_len: DEFAULT_MAX_HEAP_LEN,
    }
  }

  /// Whether its leases wipe what they committed when they are returned.
  ///
  /// With the wipe on, a lease's drop zeroes every byte it committed,
  /// `[0, hwm)`. Bytes written into the spare capacity and never committed
  /// are not wiped.
  #[inline]
  #[must_use]
  pub const fn with_zeroize_on_return(self, on: bool) -> Self {
    Self {
      zeroize: on,
      ..self
    }
  }

  /// The limit on one allocation, in bytes.
  ///
  /// A checkout of more than `len` bytes is refused as
  /// [`CheckoutError::Oversize`]. Any other checkout allocates
  /// `max(min_len, MIN_POOLED_LEN).min(len)` bytes: it rounds a short request
  /// up to [`MIN_POOLED_LEN`], but never above the limit, so a limit below
  /// [`MIN_POOLED_LEN`] is the most it allocates. Either way the lease holds
  /// at least `min_len` bytes.
  #[inline]
  #[must_use]
  pub const fn with_max_len(self, len: u32) -> Self {
    Self {
      max_len: len,
      ..self
    }
  }

  /// Whether its leases wipe what they committed when they are returned.
  #[inline]
  pub const fn zeroize_on_return(&self) -> bool {
    self.zeroize
  }

  /// The limit on one allocation, in bytes.
  #[inline]
  pub const fn max_len(&self) -> u32 {
    self.max_len
  }

  /// A lease whose capacity is at least `min_len`, for any `min_len`, 0
  /// included: `max(min_len, MIN_POOLED_LEN).min(max_len)` bytes, in at most
  /// one allocation.
  ///
  /// # Errors
  ///
  /// [`CheckoutError::Oversize`] when `min_len` is above
  /// [`max_len`](Self::max_len()), and [`CheckoutError::Alloc`] when the
  /// allocator refuses the buffer.
  #[inline]
  pub fn checkout(&self, min_len: usize) -> Result<HeapLease, CheckoutError> {
    let limit = limit_of(self.max_len);
    if min_len > limit {
      return Err(CheckoutError::Oversize(Oversize::new(min_len, limit)));
    }
    let bytes = min_len.max(MIN_POOLED_LEN).min(limit);
    let mut buf = Vec::new();
    if buf.try_reserve_exact(bytes).is_err() {
      return Err(CheckoutError::Alloc(AllocFailed::new(bytes)));
    }
    Ok(HeapLease {
      buf,
      head: 0,
      hwm: 0,
      max_len: self.max_len,
      zeroize: self.zeroize,
    })
  }
}

impl Default for HeapBufPool {
  #[inline]
  fn default() -> Self {
    Self::new()
  }
}

impl fmt::Debug for HeapBufPool {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("HeapBufPool")
      .field("zeroize_on_return", &self.zeroize)
      .field("max_len", &self.max_len)
      .finish()
  }
}

/// A lease from a [`HeapBufPool`]: a byte window over a heap buffer that it
/// alone owns.
///
/// The buffer holds the consumed prefix `[0, head)`, the data `[head, end)`
/// and the spare capacity `[end, cap)`, in that order. Its methods are those
/// of [`BufLease`](crate::BufLease), here as inherent methods, so a caller
/// needs no `use`. Its `Debug` prints the offsets, never a byte.
pub struct HeapLease {
  /// The buffer. `end` is its length: `[0, end)` is initialized (W2), and the
  /// spare capacity is `buf.spare_capacity_mut()`.
  buf: Vec<u8>,
  /// Where the data starts: `head <= end` (W1).
  head: usize,
  /// The highest `end` reached, which bounds the wipe: `end <= hwm <= cap`
  /// (W1).
  hwm: usize,
  /// Its pool's limit on one allocation, which `relocate` keeps to.
  max_len: u32,
  /// Whether the lease wipes `[0, hwm)` when it is returned.
  zeroize: bool,
}

impl HeapLease {
  /// The buffer's capacity, in bytes: the consumed prefix, the data and the
  /// spare capacity together.
  #[inline]
  pub fn capacity(&self) -> usize {
    self.buf.capacity()
  }

  /// The data's length, in bytes.
  #[inline]
  pub fn len(&self) -> usize {
    self.buf.len().saturating_sub(self.head)
  }

  /// Whether the window holds no data.
  #[inline]
  pub fn is_empty(&self) -> bool {
    self.buf.len() <= self.head
  }

  /// The spare capacity's length, in bytes: the most that one write can
  /// append.
  #[inline]
  pub fn spare_len(&self) -> usize {
    self.buf.capacity().saturating_sub(self.buf.len())
  }

  /// The data.
  #[inline]
  pub fn data(&self) -> &[u8] {
    #[cfg(memslab_canary_overread)]
    if self.buf.len() == self.buf.capacity() {
      return self.overread_canary();
    }
    self.buf.get(self.head..).unwrap_or_default()
  }

  /// CANARY, under `memslab_canary_overread` only: the data and the byte past
  /// the end of the buffer.
  #[cfg(memslab_canary_overread)]
  fn overread_canary(&self) -> &[u8] {
    let len = self.buf.len().wrapping_sub(self.head).wrapping_add(1);
    // SAFETY: CANARY — deliberately unsound; see tests/canary.rs
    let start = unsafe { self.buf.as_ptr().add(self.head) };
    // SAFETY: CANARY — deliberately unsound; see tests/canary.rs
    unsafe { core::slice::from_raw_parts(start, len) }
  }

  /// The data, writable in place.
  #[inline]
  pub fn data_mut(&mut self) -> &mut [u8] {
    self.buf.get_mut(self.head..).unwrap_or_default()
  }

  /// The spare capacity, which may be uninitialized.
  ///
  /// Bytes written here become data only through [`commit`](Self::commit).
  #[inline]
  pub fn spare_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    self.buf.spare_capacity_mut()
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
    let end = self.buf.len();
    let new_end = match end.checked_add(n) {
      Some(new_end) if new_end <= self.buf.capacity() => new_end,
      _ => return Err(LeaseError::NoSpace(NoSpace::new(n, self.spare_len()))),
    };
    // CANARY, under `memslab_canary_uninit` only: one byte more than the
    // caller vouched for, which the proof below does not cover; see
    // tests/canary.rs.
    #[cfg(memslab_canary_uninit)]
    let new_end = if new_end < self.buf.capacity() {
      new_end.wrapping_add(1)
    } else {
      new_end
    };
    // SAFETY: U10, under this function's contract (U11). `new_end` is at most
    // `capacity()`, checked above. `[end, new_end)` is the first `n` bytes of
    // the spare capacity, which the caller vouches are initialized, so
    // `[0, new_end)` is initialized and W2 holds.
    unsafe { self.buf.set_len(new_end) };
    self.hwm = self.hwm.max(new_end);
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
    let end = self.buf.len();
    let spare = self.buf.spare_capacity_mut();
    // Captured before `f` runs, so the test compares the slice `f` returns
    // with the spare it was lent, which `f` cannot move.
    let spare_start = spare.as_ptr().cast::<u8>();
    let spare_len = spare.len();
    let n = match f(spare) {
      Ok(ret) if commit_ok(spare_start, spare_len, ret.as_ptr(), ret.len()) => ret.len(),
      Ok(_) => return Err(FillError::Detached),
      Err(error) => return Err(FillError::Inner(error)),
    };
    let new_end = match end.checked_add(n) {
      Some(new_end) if new_end <= self.buf.capacity() => new_end,
      // Unreachable while `commit_ok` holds, since then
      // `n <= spare_len == capacity - end`. The `set_len` below takes its
      // bound from this check.
      _ => return Err(FillError::Detached),
    };
    // SAFETY: U10. `new_end` is at most `capacity()`, checked above.
    // `commit_ok` held for the slice `f` returned: it started at
    // `spare_start`, the address of byte `end` of this buffer, and held `n`
    // bytes, no more than the spare, so it covered exactly `[end, new_end)`.
    // It was a live `&mut [u8]`, and a `&mut [u8]` points at initialized
    // bytes, so `[0, new_end)` is initialized and W2 holds.
    unsafe { self.buf.set_len(new_end) };
    self.hwm = self.hwm.max(new_end);
    Ok(n)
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
    let filled = self.fill_with(|spare| {
      let available = spare.len();
      match spare.get_mut(..n) {
        Some(prefix) => Ok(prefix.write_copy_of_slice(src)),
        None => Err(NoSpace::new(n, available)),
      }
    });
    match filled {
      Ok(_) => Ok(()),
      Err(FillError::Inner(no_space)) => Err(LeaseError::NoSpace(no_space)),
      // Unreachable: the closure returns a prefix of the spare it was lent,
      // which `commit_ok` accepts.
      Err(FillError::Detached) => Err(LeaseError::NoSpace(NoSpace::new(n, self.spare_len()))),
    }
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
    let len = self.len();
    if n > len {
      return Err(LeaseError::Underflow(Underflow::new(n, len)));
    }
    if n == len {
      self.buf.clear();
      self.head = 0;
      return Ok(());
    }
    // `n < len == end - head`, so `head + n < end`, which cannot overflow.
    match self.head.checked_add(n) {
      Some(head) => {
        self.head = head;
        Ok(())
      }
      None => Err(LeaseError::Underflow(Underflow::new(n, len))),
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
    // `head <= end` by W1. Testing it here keeps `copy_within`'s bound checks
    // provably dead.
    let Some(len) = self.buf.len().checked_sub(head) else {
      return;
    };
    self.buf.copy_within(head.., 0);
    self.buf.truncate(len);
    self.head = 0;
  }

  /// Empties the window.
  #[inline]
  pub fn clear(&mut self) {
    self.buf.clear();
    self.head = 0;
  }

  /// Moves the data into a lease with at least `max(min_len, len())`
  /// capacity.
  ///
  /// - With the room already, it compacts and returns this lease. It
  ///   allocates nothing, and keeps the wipe bound.
  /// - Otherwise a lease that wipes on return moves to a fresh allocation:
  ///   it copies the data there, then wipes and frees the old buffer. It never
  ///   reallocates, because a `realloc` that moved the buffer would free the
  ///   old block unwiped.
  /// - A lease that does not wipe grows its buffer in place, which may move
  ///   it, and then compacts.
  ///
  /// # Errors
  ///
  /// A [`RelocateError`] that holds this lease, untouched: with
  /// [`CheckoutError::Oversize`] when `max(min_len, len())` is above its
  /// pool's limit, and with [`CheckoutError::Alloc`] when the allocator
  /// refuses.
  #[inline]
  pub fn relocate(mut self, min_len: usize) -> Result<Self, RelocateError<Self>> {
    let needed = min_len.max(self.len());
    let limit = limit_of(self.max_len);
    if needed > limit {
      let error = CheckoutError::Oversize(Oversize::new(needed, limit));
      return Err(RelocateError::new(error, self));
    }
    if needed <= self.buf.capacity() {
      self.compact();
      return Ok(self);
    }
    let refused = CheckoutError::Alloc(AllocFailed::new(needed));
    if self.zeroize {
      let mut buf = Vec::new();
      if buf.try_reserve_exact(needed).is_err() {
        return Err(RelocateError::new(refused, self));
      }
      let mut moved = Self {
        buf,
        head: 0,
        hwm: 0,
        max_len: self.max_len,
        zeroize: self.zeroize,
      };
      // Unreachable refusal: `moved` has `needed >= len()` bytes of spare.
      if moved.extend_from_slice(self.data()).is_err() {
        return Err(RelocateError::new(refused, self));
      }
      // The old lease's drop wipes `[0, hwm)`, then frees the buffer.
      drop(self);
      return Ok(moved);
    }
    // It reserves before it compacts, so a refusal leaves the lease as it
    // was. `needed > capacity >= end`, so the difference is the growth.
    let additional = needed.saturating_sub(self.buf.len());
    if self.buf.try_reserve_exact(additional).is_err() {
      return Err(RelocateError::new(refused, self));
    }
    self.compact();
    Ok(self)
  }

  /// The data as a `Vec<u8>`, with no copy: it compacts, then hands the
  /// buffer over.
  ///
  /// A lease that wipes on return first zeroes the stale bytes past the data,
  /// `[len, hwm)`, which would otherwise travel with the buffer.
  #[inline]
  pub fn into_vec(mut self) -> Vec<u8> {
    self.compact();
    if self.zeroize {
      let stale = self.hwm.saturating_sub(self.buf.len());
      let spare = self.buf.spare_capacity_mut();
      // Clamped to the spare, which W1 makes a no-op: were `hwm` ever past
      // the capacity, the wipe would still cover every byte the buffer has.
      let stale = stale.min(spare.len());
      if let Some(tail) = spare.get_mut(..stale) {
        tail.zeroize();
      }
    }
    let buf = mem::take(&mut self.buf);
    self.hwm = 0;
    buf
  }
}

impl Drop for HeapLease {
  #[inline]
  fn drop(&mut self) {
    if !self.zeroize {
      return;
    }
    // Every byte the lease committed, `[0, hwm)`, seen as `MaybeUninit`,
    // and clamped to the buffer, which W1 makes a no-op: were `hwm` ever past
    // the capacity, the wipe would still cover every byte the buffer has.
    self.buf.clear();
    let spare = self.buf.spare_capacity_mut();
    let len = self.hwm.min(spare.len());
    if let Some(committed) = spare.get_mut(..len) {
      committed.zeroize();
    }
  }
}

impl fmt::Debug for HeapLease {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("HeapLease")
      .field("head", &self.head)
      .field("end", &self.buf.len())
      .field("cap", &self.buf.capacity())
      .field("hwm", &self.hwm)
      .field("zeroize", &self.zeroize)
      .finish()
  }
}

impl crate::traits::sealed::Sealed for HeapBufPool {}

impl crate::traits::sealed::Sealed for HeapLease {}

impl crate::BufPool for HeapBufPool {
  type Lease = HeapLease;

  #[inline]
  fn checkout(&self, min_len: usize) -> Result<HeapLease, CheckoutError> {
    HeapBufPool::checkout(self, min_len)
  }
}

impl crate::BufLease for HeapLease {
  #[inline]
  fn capacity(&self) -> usize {
    HeapLease::capacity(self)
  }

  #[inline]
  fn len(&self) -> usize {
    HeapLease::len(self)
  }

  #[inline]
  fn is_empty(&self) -> bool {
    HeapLease::is_empty(self)
  }

  #[inline]
  fn spare_len(&self) -> usize {
    HeapLease::spare_len(self)
  }

  #[inline]
  fn data(&self) -> &[u8] {
    HeapLease::data(self)
  }

  #[inline]
  fn data_mut(&mut self) -> &mut [u8] {
    HeapLease::data_mut(self)
  }

  #[inline]
  fn spare_mut(&mut self) -> &mut [MaybeUninit<u8>] {
    HeapLease::spare_mut(self)
  }

  #[inline]
  unsafe fn commit(&mut self, n: usize) -> Result<(), LeaseError> {
    // SAFETY: U11. The trait's contract for `commit` is the inherent one's,
    // word for word, and the caller upholds it.
    unsafe { HeapLease::commit(self, n) }
  }

  #[inline]
  fn fill_with<E, F>(&mut self, f: F) -> Result<usize, FillError<E>>
  where
    F: for<'a> FnOnce(&'a mut [MaybeUninit<u8>]) -> Result<&'a mut [u8], E>,
  {
    HeapLease::fill_with(self, f)
  }

  #[inline]
  fn extend_from_slice(&mut self, src: &[u8]) -> Result<(), LeaseError> {
    HeapLease::extend_from_slice(self, src)
  }

  #[inline]
  fn consume(&mut self, n: usize) -> Result<(), LeaseError> {
    HeapLease::consume(self, n)
  }

  #[inline]
  fn compact(&mut self) {
    HeapLease::compact(self);
  }

  #[inline]
  fn clear(&mut self) {
    HeapLease::clear(self);
  }

  #[inline]
  fn relocate(self, min_len: usize) -> Result<Self, RelocateError<Self>> {
    HeapLease::relocate(self, min_len)
  }
}

/// A limit as a `usize`. A limit that a `usize` cannot hold is above every
/// length, so it reads as `usize::MAX`.
#[inline]
fn limit_of(max_len: u32) -> usize {
  usize::try_from(max_len).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests;
