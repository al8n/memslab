//! The errors. A refused operation leaves the pool and the lease as they were,
//! and its payload carries the numbers behind the refusal.

use core::fmt;

#[cfg(any(feature = "std", feature = "alloc"))]
use crate::VecCacheConfig;
use crate::{DEFAULT_SLOT_ALIGN, MAX_CLASSES, MAX_SLOTS, SizeClass};

/// Why a checkout, or the allocation a relocation needs, was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CheckoutError {
  /// The request is above the pool's limit on one allocation.
  #[error("requested {} bytes, above the limit of {}", .0.requested(), .0.limit())]
  Oversize(Oversize),
  /// The class has no free slot, and the pool's fallback refuses the heap.
  #[error("size class {} has no free slot", .0.index())]
  Exhausted(SizeClass),
  /// The pool has no class with this index.
  #[error("the pool has no size class {}", .0.index())]
  NoSuchClass(SizeClass),
  /// The allocator refused the buffer.
  #[error("the allocator refused {} bytes", .0.bytes())]
  Alloc(AllocFailed),
}

/// Why a pool configuration was refused.
///
/// Every check runs when the configuration is resolved, on any thread. Only
/// [`Alloc`](Self::Alloc), [`Lock`](Self::Lock) and
/// [`LockUnsupported`](Self::LockUnsupported), which are about the arenas'
/// memory, wait for the pool to be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BuildError {
  /// The configuration resolves to no size class: an empty explicit list.
  #[error("the configuration resolves to no size class")]
  NoClasses,
  /// The explicit list holds more than [`MAX_CLASSES`] classes.
  #[error("{} size classes, above the limit of {}", .0.given(), MAX_CLASSES)]
  TooManyClasses(TooManyClasses),
  /// The slot alignment is not a power of two of at least
  /// [`DEFAULT_SLOT_ALIGN`].
  #[error(
    "slot alignment {} is not a power of two of at least {}",
    .0.align(),
    DEFAULT_SLOT_ALIGN
  )]
  SlotAlign(BadAlign),
  /// An exact slot size of 0, or a minimum whose rounding up to the slot
  /// alignment passes `u32::MAX`.
  #[error(
    "class {}: slot size {} is zero, or rounds up past u32::MAX",
    .0.position(),
    .0.slot_size()
  )]
  SlotSize(ClassFault),
  /// An exact slot size that is not a multiple of the slot alignment.
  #[error(
    "class {}: slot size {} is not a multiple of the slot alignment",
    .0.position(),
    .0.slot_size()
  )]
  SlotNotAligned(ClassFault),
  /// A slot count of 0, or above [`MAX_SLOTS`], alone or after a merge.
  #[error("class {}: {} slots, outside 1 to {}", .0.position(), .0.slots(), MAX_SLOTS)]
  SlotCount(ClassFault),
  /// A slot size that is not strictly above the class before it, once
  /// rounded. An explicit list never merges two classes.
  #[error(
    "class {}: slot size {} is not above the class before it",
    .0.position(),
    .0.slot_size()
  )]
  ClassOrder(ClassFault),
  /// The class's arena would exceed `isize::MAX` bytes.
  #[error(
    "class {}: {} slots of {} bytes exceed isize::MAX",
    .0.position(),
    .0.slots(),
    .0.slot_size()
  )]
  ArenaTooLarge(ClassFault),
  /// The allocator, or the system, refused the class's arena or its free
  /// stack.
  #[error(
    "class {}: the allocator refused {} slots of {} bytes",
    .0.position(),
    .0.slots(),
    .0.slot_size()
  )]
  Alloc(ClassFault),
  /// The process may not lock as much memory as the pool's arenas take.
  #[error("{0}")]
  Lock(LockRefused),
  /// The pool was asked to lock its arenas into memory, and they come from the
  /// global allocator, as they do everywhere but with `std` on Linux.
  #[error("arenas can be locked into memory only with `std` on Linux")]
  LockUnsupported,
}

/// Why a [`BufLease`](crate::BufLease) window operation was refused. The
/// window is unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LeaseError {
  /// A write longer than the spare capacity.
  #[error("needs {} bytes of spare capacity, {} available", .0.requested(), .0.available())]
  NoSpace(NoSpace),
  /// A consume longer than the data.
  #[error("consumes {} bytes, {} buffered", .0.requested(), .0.available())]
  Underflow(Underflow),
}

/// The payload of [`CheckoutError::Oversize`]: a request above a limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Oversize {
  requested: usize,
  limit: usize,
}

impl Oversize {
  /// A request of `requested` bytes, refused against `limit`.
  #[cfg(any(feature = "std", feature = "alloc", test))]
  #[inline]
  pub(crate) const fn new(requested: usize, limit: usize) -> Self {
    Self { requested, limit }
  }

  /// The bytes requested.
  #[inline]
  pub const fn requested(&self) -> usize {
    self.requested
  }

  /// The limit the request is above, in bytes.
  #[inline]
  pub const fn limit(&self) -> usize {
    self.limit
  }
}

/// An allocation the allocator refused: the payload of
/// [`CheckoutError::Alloc`], and what a constructor returns when nothing else
/// can go wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the allocator refused {bytes} bytes")]
pub struct AllocFailed {
  bytes: usize,
}

impl AllocFailed {
  /// A refused allocation of `bytes` bytes.
  #[cfg(any(feature = "std", feature = "alloc", test))]
  #[inline]
  pub(crate) const fn new(bytes: usize) -> Self {
    Self { bytes }
  }

  /// The bytes asked of the allocator.
  #[inline]
  pub const fn bytes(&self) -> usize {
    self.bytes
  }
}

/// The payload of [`BuildError::TooManyClasses`]: how many classes the list
/// held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooManyClasses {
  given: usize,
}

impl TooManyClasses {
  /// A list of `given` classes.
  #[inline]
  pub(crate) const fn new(given: usize) -> Self {
    Self { given }
  }

  /// The number of classes the list held.
  #[inline]
  pub const fn given(&self) -> usize {
    self.given
  }
}

/// The payload of [`BuildError::SlotAlign`]: the alignment refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadAlign {
  align: usize,
}

impl BadAlign {
  /// A refused slot alignment of `align` bytes.
  #[inline]
  pub(crate) const fn new(align: usize) -> Self {
    Self { align }
  }

  /// The slot alignment the configuration asked for, in bytes.
  #[inline]
  pub const fn align(&self) -> usize {
    self.align
  }
}

/// The payload of the [`BuildError`] variants that name one class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClassFault {
  position: usize,
  slot_size: u32,
  slots: u16,
}

impl ClassFault {
  /// The class at `position`, with `slot_size` and `slots`.
  #[inline]
  pub(crate) const fn new(position: usize, slot_size: u32, slots: u16) -> Self {
    Self {
      position,
      slot_size,
      slots,
    }
  }

  /// The class's index in the list being resolved: the explicit list, or the
  /// default one. For [`BuildError::ArenaTooLarge`] and [`BuildError::Alloc`]
  /// it is the index among the resolved classes, which is the same for an
  /// explicit list.
  #[inline]
  pub const fn position(&self) -> usize {
    self.position
  }

  /// The class's slot size, in bytes: the resolved size where the class has
  /// one, and the size its spec gave otherwise.
  #[inline]
  pub const fn slot_size(&self) -> u32 {
    self.slot_size
  }

  /// The class's slot count.
  #[inline]
  pub const fn slots(&self) -> u16 {
    self.slots
  }
}

/// The payload of [`BuildError::Lock`]: how much memory the pool needed to
/// lock, and how much this process may lock.
///
/// The system gives the same answer when the process has too many mappings. So
/// if [`allowed`](Self::allowed) is `None`, or well above what the process has
/// locked and [`needed`](Self::needed) together, that is the cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockRefused {
  needed: usize,
  allowed: Option<u64>,
}

impl LockRefused {
  /// A lock of `needed` bytes, refused under the limit `allowed`.
  #[allow(dead_code, reason = "only a pool that maps its arenas can lock them")]
  #[inline]
  pub(crate) const fn new(needed: usize, allowed: Option<u64>) -> Self {
    Self { needed, allowed }
  }

  /// The bytes that locking every arena of the pool takes.
  #[inline]
  pub const fn needed(&self) -> usize {
    self.needed
  }

  /// The limit on what this process may lock, in bytes, or `None` for no
  /// limit: `RLIMIT_MEMLOCK`, as it was when the lock was refused. All the
  /// memory that the process has locked counts against it, not this pool's
  /// alone.
  #[inline]
  pub const fn allowed(&self) -> Option<u64> {
    self.allowed
  }
}

impl fmt::Display for LockRefused {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(
      f,
      "locking the arenas needs {} bytes, and RLIMIT_MEMLOCK allows this process ",
      self.needed
    )?;
    match self.allowed {
      Some(allowed) => write!(f, "{allowed} bytes in all"),
      None => f.write_str("any amount"),
    }
  }
}

/// The payload of [`LeaseError::NoSpace`]: a write longer than the spare
/// capacity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoSpace {
  requested: usize,
  available: usize,
}

impl NoSpace {
  /// A write of `requested` bytes, refused with `available` bytes of spare
  /// capacity.
  #[cfg(any(feature = "std", feature = "alloc", test))]
  #[inline]
  pub(crate) const fn new(requested: usize, available: usize) -> Self {
    Self {
      requested,
      available,
    }
  }

  /// The bytes the write needed.
  #[inline]
  pub const fn requested(&self) -> usize {
    self.requested
  }

  /// The spare capacity there was, in bytes.
  #[inline]
  pub const fn available(&self) -> usize {
    self.available
  }
}

/// The payload of [`LeaseError::Underflow`]: a consume longer than the data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Underflow {
  requested: usize,
  available: usize,
}

impl Underflow {
  /// A consume of `requested` bytes, refused with `available` bytes of data.
  #[cfg(any(feature = "std", feature = "alloc", test))]
  #[inline]
  pub(crate) const fn new(requested: usize, available: usize) -> Self {
    Self {
      requested,
      available,
    }
  }

  /// The bytes the consume asked for.
  #[inline]
  pub const fn requested(&self) -> usize {
    self.requested
  }

  /// The data there was, in bytes.
  #[inline]
  pub const fn available(&self) -> usize {
    self.available
  }
}

/// Why a [`fill_with`](crate::BufLease::fill_with) committed nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FillError<E> {
  /// The closure returned this error.
  Inner(E),
  /// The closure returned a slice that does not start where the spare
  /// capacity starts, or that is longer than the spare capacity.
  Detached,
}

impl<E: fmt::Display> fmt::Display for FillError<E> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Inner(error) => write!(f, "the fill closure failed: {error}"),
      Self::Detached => {
        f.write_str("the filled slice does not start at the spare capacity, or is longer than it")
      }
    }
  }
}

impl<E> core::error::Error for FillError<E>
where
  E: core::error::Error + 'static,
{
  fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
    match self {
      Self::Inner(error) => Some(error),
      Self::Detached => None,
    }
  }
}

/// A refused [`relocate`](crate::BufLease::relocate). It holds the lease,
/// untouched, so its data is not lost.
#[derive(Debug)]
pub struct RelocateError<L> {
  error: CheckoutError,
  lease: L,
}

impl<L> RelocateError<L> {
  /// A relocation of `lease` refused for `error`.
  #[cfg(any(feature = "std", feature = "alloc", test))]
  #[inline]
  pub(crate) fn new(error: CheckoutError, lease: L) -> Self {
    Self { error, lease }
  }

  /// Why the relocation was refused.
  #[inline]
  pub fn error(&self) -> CheckoutError {
    self.error
  }

  /// The lease, as it was before the relocation was asked for.
  #[inline]
  pub fn into_lease(self) -> L {
    self.lease
  }
}

impl<L> fmt::Display for RelocateError<L> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "relocation refused: {}", self.error)
  }
}

impl<L: fmt::Debug> core::error::Error for RelocateError<L> {}

/// Why [`ScratchSlab::try_borrow`](crate::ScratchSlab::try_borrow) was refused:
/// a [`ScratchGuard`](crate::ScratchGuard) is already alive.
#[cfg(any(feature = "std", feature = "alloc"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the scratch slab is already borrowed")]
pub struct ScratchBusy;

/// Why [`LocalVecCache::new`](crate::LocalVecCache::new) failed.
#[cfg(any(feature = "std", feature = "alloc"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum VecCacheError {
  /// The configuration had a zero count, a zero capacity, or a maximum
  /// capacity below the capacity.
  #[error(
    "a vec cache needs a nonzero count and capacity, and a cap of at least the capacity: count {}, capacity {}, cap {}",
    .0.count(),
    .0.capacity(),
    .0.max_capacity()
  )]
  Config(VecCacheConfig),
  /// The allocator refused the stack or one of the pre-reserved `Vec<u8>`
  /// buffers.
  #[error("the allocator refused {} bytes", .0.bytes())]
  Alloc(AllocFailed),
}

#[cfg(test)]
mod tests;
