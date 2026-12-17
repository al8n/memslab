//! The errors. A refused operation leaves the pool and the lease as they were,
//! and its payload carries the numbers behind the refusal.

use core::fmt;

/// Why a checkout, or the allocation a relocation needs, was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CheckoutError {
  /// The request is above the pool's limit on one allocation.
  #[error("requested {} bytes, above the limit of {}", .0.requested(), .0.limit())]
  Oversize(Oversize),
  /// The allocator refused the buffer.
  #[error("the allocator refused {} bytes", .0.bytes())]
  Alloc(AllocFailed),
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

/// The payload of [`CheckoutError::Alloc`]: the allocation the allocator
/// refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

#[cfg(test)]
mod tests;
