//! [`LocalSlabPool`] and [`ClassStats`] (design §2.5): the pool over the lease
//! capsule, and its fallback policy. Safe code.
//!
//! The hot paths make one class lookup each. A miss goes to a cold handler,
//! which applies the policy of §2.5. A handler returns a heap buffer's parts,
//! never a lease: the lease capsule builds every lease, so the hot path and
//! the cold one join on scalars, not through memory.
//!
//! | Case | `Never` | `Oversize` | `OversizeAndExhausted` |
//! |---|---|---|---|
//! | above every class, and at most `max_heap_len` | `Oversize` | a heap lease of `min_len` | a heap lease of `min_len` |
//! | above every class, and above `max_heap_len` | `Oversize` | `Oversize` | `Oversize` |
//! | the class has no free slot | `Exhausted` | `Exhausted` | a heap lease of the slot size, or `Exhausted` above `max_heap_len` |
//!
//! `Oversize.limit` is the pool's ceiling, so `requested > limit` holds
//! exactly when `Oversize` is returned: the largest slot size under `Never`,
//! and `max(largest slot size, max_heap_len)` otherwise.

use core::fmt;
use std::rc::Rc;

use super::{
  lease::{HeapParts, PoolInner, SlabLease, heap_parts},
  pages::Trimmed,
};
use crate::{
  BuildError, CheckoutError, ClassSpec, HeapFallback, Oversize, PoolConfig, ResolvedConfig,
  SizeClass,
};

/// The slab pool: one arena of fixed-size slots per size class, and a heap
/// fallback for what the classes cannot serve.
///
/// It is a cheap handle: clones share one pool. It and its leases are neither
/// `Send` nor `Sync`, for a thread-per-core runtime. A lease keeps the pool's
/// arenas alive, so the arenas are freed when the last handle and the last
/// lease are gone.
///
/// With `std` on Linux the pool maps each arena itself, as private anonymous
/// memory, with a page without access behind it: an access that runs past the
/// last slot into that page ends the process. Everywhere else the arenas come
/// from the global allocator.
#[derive(Clone)]
pub struct LocalSlabPool(Rc<PoolInner>);

/// One size class's statistics: its slot count, its free slots, and the
/// exhaustion fallbacks the heap served for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClassStats {
  slots: u16,
  free: u16,
  fallbacks: u32,
}

impl LocalSlabPool {
  /// Resolves `config`, then allocates the pool's arenas.
  ///
  /// # Errors
  ///
  /// What [`PoolConfig::resolve`] refuses, and what
  /// [`from_resolved`](Self::from_resolved) does.
  #[inline]
  pub fn new(config: PoolConfig) -> Result<Self, BuildError> {
    Self::from_resolved(&config.resolve()?)
  }

  /// Allocates the arenas of a resolved configuration, then locks them into
  /// memory and faults in their pages, if it asks for that.
  ///
  /// # Errors
  ///
  /// [`BuildError::Alloc`] when the system or the allocator refuses an arena or
  /// its free stack. With [`PoolConfig::with_lock`], [`BuildError::Lock`] when
  /// this process may not lock that much memory, and
  /// [`BuildError::LockUnsupported`] where arenas cannot be locked.
  #[inline]
  pub fn from_resolved(config: &ResolvedConfig) -> Result<Self, BuildError> {
    Ok(Self(Rc::new(PoolInner::new(config)?)))
  }

  /// A lease of the smallest class whose slot holds `min_len` bytes, for any
  /// `min_len`, 0 included. A request above every class, or a class with no
  /// free slot, goes to the pool's [`HeapFallback`].
  ///
  /// # Errors
  ///
  /// [`CheckoutError::Oversize`] and [`CheckoutError::Exhausted`] where the
  /// fallback refuses, and [`CheckoutError::Alloc`] when the allocator
  /// refuses a heap lease.
  #[inline]
  pub fn checkout(&self, min_len: usize) -> Result<SlabLease, CheckoutError> {
    checkout_from(&self.0, min_len)
  }

  /// A lease of `class`, which skips the class scan: for a caller that
  /// computed [`class_for`](Self::class_for) once. An empty class goes to the
  /// pool's [`HeapFallback`].
  ///
  /// # Errors
  ///
  /// [`CheckoutError::NoSuchClass`] when the pool has no class `class`,
  /// [`CheckoutError::Exhausted`] where the fallback refuses, and
  /// [`CheckoutError::Alloc`] when the allocator refuses a heap lease.
  #[inline]
  pub fn checkout_class(&self, class: SizeClass) -> Result<SlabLease, CheckoutError> {
    checkout_class_from(&self.0, class)
  }

  /// A lease of a slot of `class`, or `None` when none is free, or when the
  /// pool has no class `class`.
  ///
  /// It is never a heap lease, whatever the pool's [`HeapFallback`] says, and
  /// a `None` counts as no fallback in [`ClassStats`].
  #[inline]
  pub fn checkout_slot(&self, class: SizeClass) -> Option<SlabLease> {
    SlabLease::checkout_slot(&self.0, class)
  }

  /// Gives the memory of free slots back to the system, as after a burst, and
  /// keeps the memory of `keep` free slots of each class: of those returned
  /// last, which the pool hands out first.
  ///
  /// The slots stay free and can be checked out as before. A slot whose memory
  /// went back takes new memory when it is next written, one page fault for
  /// each page.
  ///
  /// The system takes whole pages. So a page goes back only when every slot
  /// that touches it is free and not one of the `keep`, which matters where a
  /// page is larger than a slot. A page that the system refuses is not counted
  /// in what this returns.
  ///
  /// It allocates nothing, and makes one system call for each run of
  /// neighbouring free slots: many of them, if the free slots are scattered.
  /// Call it when there is time.
  ///
  /// Only arenas that the pool maps itself, with `std` on Linux, can give
  /// memory back, and arenas that are
  /// [locked into memory](PoolConfig::with_lock) do not. Otherwise this does
  /// nothing, and returns zeroes.
  ///
  /// Do not trim a pool whose arenas are registered with the kernel, as
  /// io_uring's registered buffers are. A registration holds the pages that it
  /// found. A trimmed slot gets others, and the kernel goes on using the old
  /// ones, so the two sides no longer see the same bytes. Nothing in this crate
  /// registers an arena. A slot that is only lent to the kernel is not free,
  /// and is never trimmed.
  #[inline]
  pub fn trim(&self, keep: u16) -> Trimmed {
    self.0.trim(keep)
  }

  /// The smallest class whose slot holds `min_len` bytes, or `None` when no
  /// class does.
  #[inline]
  pub fn class_for(&self, min_len: usize) -> Option<SizeClass> {
    self.0.arenas().class_for(min_len)
  }

  /// Each class and its exact spec, smallest first.
  #[inline]
  pub fn classes(&self) -> impl ExactSizeIterator<Item = (SizeClass, ClassSpec)> + '_ {
    SizeClass::all().zip(self.0.arenas().specs().iter().copied())
  }

  /// The statistics of `class`, or `None` when the pool has no such class.
  #[inline]
  pub fn stats(&self, class: SizeClass) -> Option<ClassStats> {
    let arena = self.0.arenas().get(class)?;
    Some(ClassStats {
      slots: arena.slots(),
      free: arena.free(),
      fallbacks: self.0.fallbacks(class),
    })
  }

  /// The requests above every class that the heap served, saturating.
  #[inline]
  pub fn oversize_fallbacks(&self) -> u32 {
    self.0.oversize_fallbacks()
  }

  /// Whether a lease of this pool wipes the bytes that it committed before its
  /// memory returns.
  #[inline]
  pub fn zeroize_on_return(&self) -> bool {
    self.0.zeroize_on_return()
  }

  /// The slot alignment, in bytes.
  #[inline]
  pub fn slot_align(&self) -> usize {
    self.0.slot_align()
  }

  /// The arena alignment, in bytes: the larger of the host's page size and
  /// the slot alignment.
  #[inline]
  pub fn arena_align(&self) -> usize {
    self.0.arenas().arena_align()
  }
}

impl fmt::Debug for LocalSlabPool {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("LocalSlabPool")
      .field("classes", &self.0.arenas().specs())
      .field("slot_align", &self.slot_align())
      .field("arena_align", &self.arena_align())
      .field("zeroize_on_return", &self.0.zeroize_on_return())
      .field("heap_fallback", &self.0.fallback())
      .field("max_heap_len", &self.0.max_heap_len())
      .field("lock", &self.0.locked())
      .finish()
  }
}

impl ClassStats {
  /// The class's slot count.
  #[inline]
  pub const fn slots(&self) -> u16 {
    self.slots
  }

  /// The class's free slots.
  #[inline]
  pub const fn free(&self) -> u16 {
    self.free
  }

  /// The exhaustion fallbacks the heap served for the class, saturating. A
  /// refusal is not counted.
  #[inline]
  pub const fn fallbacks(&self) -> u32 {
    self.fallbacks
  }
}

/// `checkout`, for any handle of the pool: the class scan, then
/// `checkout_class_from`, or the oversize handler when no class holds
/// `min_len`.
#[inline]
pub(crate) fn checkout_from(
  inner: &Rc<PoolInner>,
  min_len: usize,
) -> Result<SlabLease, CheckoutError> {
  match inner.arenas().class_for(min_len) {
    Some(class) => checkout_class_from(inner, class),
    None => oversize(inner, min_len).map(SlabLease::from_heap),
  }
}

/// `checkout_class`, for any handle of the pool: a pop, or the miss handler
/// when the pop finds no free slot.
#[inline]
pub(crate) fn checkout_class_from(
  inner: &Rc<PoolInner>,
  class: SizeClass,
) -> Result<SlabLease, CheckoutError> {
  SlabLease::checkout_class(inner, class)
}

/// The miss handler: no such class, or an empty one. It returns the parts of
/// a heap buffer for the exhaustion fallback, which the lease capsule makes
/// into a lease.
#[cold]
#[inline]
pub(crate) fn miss(inner: &Rc<PoolInner>, class: SizeClass) -> Result<HeapParts, CheckoutError> {
  let Some(arena) = inner.arenas().get(class) else {
    return Err(CheckoutError::NoSuchClass(class));
  };
  match inner.fallback() {
    HeapFallback::Never | HeapFallback::Oversize => Err(CheckoutError::Exhausted(class)),
    HeapFallback::OversizeAndExhausted => {
      let slot_size = arena.slot_size();
      if slot_size > inner.max_heap_len() {
        return Err(CheckoutError::Exhausted(class));
      }
      let parts = heap_parts(inner, widen(slot_size))?;
      inner.count_fallback(class);
      Ok(parts)
    }
  }
}

/// The oversize handler: `min_len` is above every class. It returns the parts
/// of a heap buffer, which the lease capsule makes into a lease.
#[cold]
#[inline]
fn oversize(inner: &Rc<PoolInner>, min_len: usize) -> Result<HeapParts, CheckoutError> {
  let largest = inner
    .arenas()
    .specs()
    .last()
    .map_or(0, |spec| widen(spec.slot_size()));
  match inner.fallback() {
    HeapFallback::Never => Err(CheckoutError::Oversize(Oversize::new(min_len, largest))),
    HeapFallback::Oversize | HeapFallback::OversizeAndExhausted => {
      let max_heap_len = widen(inner.max_heap_len());
      if min_len > max_heap_len {
        let limit = largest.max(max_heap_len);
        return Err(CheckoutError::Oversize(Oversize::new(min_len, limit)));
      }
      let parts = heap_parts(inner, min_len)?;
      inner.count_oversize();
      Ok(parts)
    }
  }
}

#[cfg_attr(docsrs, doc(cfg(any(feature = "std", feature = "alloc"))))]
impl ResolvedConfig {
  /// The memory that a pool of this configuration takes, in bytes: its arenas,
  /// in whole pages, their free stacks, a count of readers for each slot, and the
  /// block that its handles and leases share. A pool takes all of it when it is
  /// built, and no more later, but for the heap leases that its [`HeapFallback`]
  /// allows.
  ///
  /// So a program can add up what its pools need, and refuse to start when that
  /// is too much.
  ///
  /// It leaves out the page without access behind each mapped arena, which
  /// takes addresses and no memory, and what an allocator adds to a block. It
  /// saturates at `usize::MAX`, which no pool that can be built comes near.
  #[inline]
  pub fn footprint(&self) -> usize {
    PoolInner::footprint(self)
  }
}

/// Builds the arenas of `config` and drops them, without the `Rc` that a
/// `LocalSlabPool` holds them in, and returns the class count. It is the
/// construction path that the no-panic shims link; it is not part of the API.
///
/// # Errors
///
/// What [`LocalSlabPool::from_resolved`] refuses.
#[doc(hidden)]
#[inline]
pub fn __build_arenas_and_drop(config: &ResolvedConfig) -> Result<usize, BuildError> {
  let inner = PoolInner::new(config)?;
  Ok(inner.arenas().specs().len())
}

/// A `u32` length as a `usize`. One that a `usize` cannot hold is above every
/// length, so it reads as `usize::MAX`.
#[inline]
fn widen(n: u32) -> usize {
  usize::try_from(n).unwrap_or(usize::MAX)
}

impl crate::traits::sealed::Sealed for LocalSlabPool {}

impl crate::BufPool for LocalSlabPool {
  type Lease = SlabLease;

  #[inline]
  fn checkout(&self, min_len: usize) -> Result<SlabLease, CheckoutError> {
    LocalSlabPool::checkout(self, min_len)
  }
}

#[cfg(test)]
mod tests;
