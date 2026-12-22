//! [`LocalVecCache`] and [`InFlightVec`]: a fixed-budget, thread-local LIFO
//! cache of `Vec<u8>`s and its in-flight leak-on-drop holder, written in safe
//! code.
//!
//! # Static allocation
//!
//! [`LocalVecCache::new`] allocates `1 + count` blocks: the stack of
//! `count * size_of::<Option<Vec<u8>>>()` bytes, and `count` untouched buffers
//! of at least `capacity` bytes via `try_reserve_exact`. Resident memory is at
//! most `count * accept_max`, plus the stack, where `accept_max` is the
//! larger of `max_capacity` and the largest capacity `new` actually received
//! from `try_reserve_exact`.
//!
//! After [`LocalVecCache::new`], [`LocalVecCache::take`], a caching
//! [`LocalVecCache::recycle`], [`LocalVecCache::config`] and
//! [`LocalVecCache::stats`] allocate and free nothing; an empty cache returns
//! `None` from `take` as backpressure. A refused `recycle` drops the refused
//! `Vec<u8>`, freeing its block if it has one; a failed `new` frees everything
//! it allocated before returning `Err`.
//!
//! # Rules and outcomes
//!
//! [`LocalVecCache::recycle`] first calls `vec.clear()`, and when
//! `zeroize_on_return` is enabled also zeroes `[0, vec.capacity())` via
//! `vec.spare_capacity_mut().zeroize()`. Then the first matching row decides:
//!
//! | Case | `Recycled` | The `Vec` |
//! |---|---|---|
//! | `capacity() < config.capacity()` | `Undersized` | dropped |
//! | `capacity() > accept_max` | `Oversized` | dropped |
//! | `top == config.count()` | `Full` | dropped |
//! | otherwise | `Cached` | stored at `stack[top]` |
//!
//! Reuse is LIFO: [`LocalVecCache::take`] pops the most recently recycled
//! `Vec<u8>`. Statistics are counted only in cold helpers on misses and
//! refusals; the hot hit and cache paths update no counter.

use core::{
  cell::Cell,
  fmt,
  mem::{self, ManuallyDrop},
};
use std::vec::Vec;

use zeroize::Zeroize;

use crate::{AllocFailed, VecCacheError};

/// Configuration for a [`LocalVecCache`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VecCacheConfig {
  count: usize,
  capacity: usize,
  max_capacity: usize,
  zeroize: bool,
}

impl VecCacheConfig {
  /// Configures a cache of `count` `Vec<u8>` buffers, each pre-reserved to at
  /// least `capacity` bytes.
  ///
  /// By default, `max_capacity` equals `capacity` and `zeroize_on_return` is
  /// `false`. Under the default cap, every cached buffer has `capacity` bytes
  /// (or the largest capacity `try_reserve_exact` built at startup), and any
  /// `Vec` that grew is refused as [`Recycled::Oversized`] — in TLS mode an
  /// omitted [`with_max_capacity`](Self::with_max_capacity) therefore loses one
  /// cached slot for good per growth, counted in
  /// [`VecCacheStats::oversized`].
  #[inline]
  pub const fn new(count: usize, capacity: usize) -> Self {
    Self {
      count,
      capacity,
      max_capacity: capacity,
      zeroize: false,
    }
  }

  /// Sets the maximum capacity, in bytes, accepted by
  /// [`LocalVecCache::recycle`].
  ///
  /// In TLS mode, where a `Vec` may grow once through an exempt window, pass
  /// `2 * capacity` so grown buffers recycle as [`Recycled::Cached`] rather
  /// than being refused as [`Recycled::Oversized`] and lost for good.
  #[inline]
  #[must_use]
  pub const fn with_max_capacity(self, max_capacity: usize) -> Self {
    Self {
      max_capacity,
      ..self
    }
  }

  /// Sets whether [`LocalVecCache::recycle`] zeroizes the entire capacity
  /// `[0, capacity())` of each `Vec<u8>` it is given, cached or refused.
  ///
  /// The cache's drop has nothing left to wipe: every block in it was wiped on
  /// the way in, or was never handed out.
  ///
  /// The wipe reaches only what comes back. It does not cover a block that a
  /// growing `Vec` left behind, a `Vec` that is dropped instead of recycled, or
  /// one that an [`InFlightVec`] leaked.
  #[inline]
  #[must_use]
  pub const fn with_zeroize_on_return(self, on: bool) -> Self {
    Self {
      zeroize: on,
      ..self
    }
  }

  /// The fixed number of `Vec<u8>` buffers in the cache.
  #[inline]
  pub const fn count(&self) -> usize {
    self.count
  }

  /// The minimum capacity, in bytes, of every cached `Vec<u8>`.
  #[inline]
  pub const fn capacity(&self) -> usize {
    self.capacity
  }

  /// The configured maximum capacity, in bytes, accepted by `recycle`.
  #[inline]
  pub const fn max_capacity(&self) -> usize {
    self.max_capacity
  }

  /// Whether `recycle` zeroizes the buffer's capacity.
  #[inline]
  pub const fn zeroize_on_return(&self) -> bool {
    self.zeroize
  }
}

/// The outcome of [`LocalVecCache::recycle`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[must_use]
pub enum Recycled {
  /// The `Vec` was cleared (and wiped if configured) and pushed onto the cache.
  Cached,
  /// The cache stack already held `count` buffers; the `Vec` was dropped.
  Full,
  /// The `Vec`'s capacity was below `config.capacity()`; it was dropped.
  Undersized,
  /// The `Vec`'s capacity exceeded [`LocalVecCache::accept_max`]; it was
  /// dropped.
  Oversized,
}

/// Snapshot of a [`LocalVecCache`]'s current occupancy and refusal counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VecCacheStats {
  cached: usize,
  misses: u64,
  full: u64,
  undersized: u64,
  oversized: u64,
}

impl VecCacheStats {
  /// Number of `Vec<u8>` buffers currently available in the cache.
  #[inline]
  pub const fn cached(&self) -> usize {
    self.cached
  }

  /// Number of [`LocalVecCache::take`] calls that returned `None`, saturating.
  #[inline]
  pub const fn misses(&self) -> u64 {
    self.misses
  }

  /// Number of [`LocalVecCache::recycle`] calls refused as [`Recycled::Full`],
  /// saturating.
  #[inline]
  pub const fn full(&self) -> u64 {
    self.full
  }

  /// Number of [`LocalVecCache::recycle`] calls refused as
  /// [`Recycled::Undersized`], saturating.
  #[inline]
  pub const fn undersized(&self) -> u64 {
    self.undersized
  }

  /// Number of [`LocalVecCache::recycle`] calls refused as
  /// [`Recycled::Oversized`], saturating.
  #[inline]
  pub const fn oversized(&self) -> u64 {
    self.oversized
  }
}

/// A thread-local, fixed-budget LIFO cache of pre-reserved `Vec<u8>` buffers.
///
/// It is `Send` and `!Sync`, so it may be constructed at startup on any thread
/// and moved to its worker thread. Its `Debug` never prints any buffer byte.
pub struct LocalVecCache {
  stack: Vec<Cell<Option<Vec<u8>>>>,
  top: Cell<usize>,
  config: VecCacheConfig,
  accept_max: usize,
  misses: Cell<u64>,
  full: Cell<u64>,
  undersized: Cell<u64>,
  oversized: Cell<u64>,
}

impl LocalVecCache {
  /// Builds a cache with `config.count()` pre-reserved `Vec<u8>`s.
  ///
  /// Validates `config` before allocating: `count` and `capacity` must be
  /// nonzero and `max_capacity >= capacity`. If any allocation fails, all
  /// buffers already allocated are freed before returning `Err`.
  ///
  /// # Errors
  ///
  /// [`VecCacheError::Config`] when `count == 0`, `capacity == 0`, or
  /// `max_capacity < capacity`. [`VecCacheError::Alloc`] when the allocator
  /// refuses the stack or one of the buffers.
  #[inline]
  pub fn new(config: VecCacheConfig) -> Result<Self, VecCacheError> {
    if config.count == 0 || config.capacity == 0 || config.max_capacity < config.capacity {
      return Err(VecCacheError::Config(config));
    }
    let stack_bytes = config
      .count
      .saturating_mul(mem::size_of::<Cell<Option<Vec<u8>>>>());
    let mut stack: Vec<Cell<Option<Vec<u8>>>> = Vec::new();
    if stack.try_reserve_exact(config.count).is_err() {
      return Err(VecCacheError::Alloc(AllocFailed::new(stack_bytes)));
    }
    let mut built_max = config.capacity;
    for _ in 0..config.count {
      let mut vec = Vec::new();
      if vec.try_reserve_exact(config.capacity).is_err() {
        return Err(VecCacheError::Alloc(AllocFailed::new(config.capacity)));
      }
      built_max = built_max.max(vec.capacity());
      // Capacity is already reserved above; guard in `push`'s own terms so
      // the optimizer drops the growth/panic path.
      if stack.len() == stack.capacity() {
        return Err(VecCacheError::Alloc(AllocFailed::new(stack_bytes)));
      }
      stack.push(Cell::new(Some(vec)));
    }
    let accept_max = config.max_capacity.max(built_max);
    Ok(Self {
      stack,
      top: Cell::new(config.count),
      config,
      accept_max,
      misses: Cell::new(0),
      full: Cell::new(0),
      undersized: Cell::new(0),
      oversized: Cell::new(0),
    })
  }

  /// The largest capacity [`recycle`](Self::recycle) accepts, in bytes: the
  /// larger of [`VecCacheConfig::max_capacity`] and the largest capacity the
  /// allocator gave a buffer in [`new`](Self::new).
  #[inline]
  pub const fn accept_max(&self) -> usize {
    self.accept_max
  }

  /// Pops the most recently recycled `Vec<u8>`, returning `None` if the cache
  /// is empty.
  ///
  /// Every returned `Vec<u8>` has `len() == 0` and a capacity from
  /// `config.capacity()` to [`accept_max`](Self::accept_max). Allocates and
  /// frees nothing.
  #[inline]
  #[must_use]
  pub fn take(&self) -> Option<Vec<u8>> {
    let top = self.top.get();
    let Some(next) = top.checked_sub(1) else {
      self.record_miss();
      return None;
    };
    let Some(slot) = self.stack.get(next) else {
      self.record_miss();
      return None;
    };
    let vec = slot.take();
    if vec.is_none() {
      self.record_miss();
      return None;
    }
    self.top.set(next);
    vec
  }

  /// Returns a `Vec<u8>` to the cache, or drops it if out of range or full.
  ///
  /// Always clears `vec` first, and if `zeroize_on_return` is enabled also
  /// zeroizes its entire capacity `[0, vec.capacity())` before deciding the
  /// outcome.
  ///
  /// A `Vec` from elsewhere is accepted when its capacity is in range. A program
  /// with one cache that wipes and one that does not has to keep their buffers
  /// apart: a `Vec` recycled into the wrong one stays there, and without the
  /// wipe its old bytes stay in its spare capacity.
  #[inline]
  pub fn recycle(&self, mut vec: Vec<u8>) -> Recycled {
    vec.clear();
    if self.config.zeroize {
      vec.spare_capacity_mut().zeroize();
    }
    let cap = vec.capacity();
    if cap < self.config.capacity {
      self.record_undersized();
      return Recycled::Undersized;
    }
    if cap > self.accept_max {
      self.record_oversized();
      return Recycled::Oversized;
    }
    let top = self.top.get();
    if top >= self.config.count {
      self.record_full();
      return Recycled::Full;
    }
    let Some(slot) = self.stack.get(top) else {
      self.record_full();
      return Recycled::Full;
    };
    slot.set(Some(vec));
    self.top.set(top.saturating_add(1));
    Recycled::Cached
  }

  /// The configuration this cache was built with.
  #[inline]
  pub fn config(&self) -> VecCacheConfig {
    self.config
  }

  /// Current cached count and refusal/miss counters.
  #[inline]
  pub fn stats(&self) -> VecCacheStats {
    VecCacheStats {
      cached: self.top.get(),
      misses: self.misses.get(),
      full: self.full.get(),
      undersized: self.undersized.get(),
      oversized: self.oversized.get(),
    }
  }

  #[cold]
  #[inline]
  fn record_miss(&self) {
    self.misses.set(self.misses.get().saturating_add(1));
  }

  #[cold]
  #[inline]
  fn record_full(&self) {
    self.full.set(self.full.get().saturating_add(1));
  }

  #[cold]
  #[inline]
  fn record_undersized(&self) {
    self.undersized.set(self.undersized.get().saturating_add(1));
  }

  #[cold]
  #[inline]
  fn record_oversized(&self) {
    self.oversized.set(self.oversized.get().saturating_add(1));
  }
}

impl fmt::Debug for LocalVecCache {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("LocalVecCache")
      .field("config", &self.config)
      .field("accept_max", &self.accept_max)
      .field("stats", &self.stats())
      .finish()
  }
}

/// An in-flight holder for a `Vec<u8>` whose buffer is being read by an
/// asynchronous operation (such as an `io_uring` `SEND` or `SEND_ZC`).
///
/// While held, nothing reaches the inner `Vec<u8>` mutably, so its block is
/// never reallocated, written, or freed. Dropping an `InFlightVec` leaks its
/// allocation so a still-reading operation cannot observe a freed block.
///
/// # Teardown contract
///
/// On connection teardown with a send in flight, cancel the operation, reap
/// its final completion (including any `SEND_ZC` notification), and only then
/// call [`complete`](Self::complete) to recover and recycle the `Vec<u8>`.
/// Every dropped `InFlightVec` loses one `Vec` from a fixed-count cache for
/// good; dropping is the last resort when the ring itself is being torn down.
///
/// Calling [`complete`](Self::complete) is safe because `memslab`'s soundness
/// never depends on when it runs: the submitter's own `unsafe` submission
/// carries the proof that the block outlives every operation referencing it,
/// and keeps this holder private to that code.
#[must_use = "dropping an InFlightVec leaks its buffer"]
pub struct InFlightVec {
  vec: ManuallyDrop<Vec<u8>>,
}

impl InFlightVec {
  /// Wraps `vec` in an in-flight holder without copying or reallocating.
  #[inline]
  pub fn new(vec: Vec<u8>) -> Self {
    Self {
      vec: ManuallyDrop::new(vec),
    }
  }

  /// Pointer to the start of the `Vec`'s allocation, unchanged until
  /// [`complete`](Self::complete).
  #[inline]
  pub fn as_ptr(&self) -> *const u8 {
    self.vec.as_ptr()
  }

  /// Initialized byte length of the held `Vec`.
  #[inline]
  pub fn len(&self) -> usize {
    self.vec.len()
  }

  /// Whether the held `Vec` has length `0`.
  #[inline]
  pub fn is_empty(&self) -> bool {
    self.vec.is_empty()
  }

  /// Unwraps the original `Vec<u8>` (same pointer, length, and capacity).
  #[inline]
  pub fn complete(self) -> Vec<u8> {
    ManuallyDrop::into_inner(self.vec)
  }
}

impl fmt::Debug for InFlightVec {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("InFlightVec")
      .field("len", &self.vec.len())
      .field("capacity", &self.vec.capacity())
      .finish()
  }
}

#[cfg(test)]
mod tests;
