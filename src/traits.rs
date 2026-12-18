//! The pool traits, and the commit predicate their leases share.
//!
//! This module is a capsule (design §4) for two reasons, and it holds no
//! `unsafe` block:
//! - it declares `unsafe fn commit`, which the `unsafe_code` lint reports;
//! - it holds `commit_ok`, the predicate that every `fill_with` commits
//!   under, and that the `set_len` proofs of the leases rely on (U10).

use core::mem::MaybeUninit;

use crate::{CheckoutError, FillError, LeaseError, RelocateError};

/// Seals `BufPool` and `BufLease`: only this crate implements them.
pub(crate) mod sealed {
  /// Implemented by every pool and lease type of this crate, and by nothing
  /// else, since no path outside the crate names it.
  pub trait Sealed {}
}

/// A lease: a byte window over a buffer that the lease alone owns while it
/// lives.
///
/// The buffer holds three regions, in order: the consumed prefix
/// `[0, head)`, the data `[head, end)`, and the spare capacity `[end, cap)`.
/// `[0, end)` is always initialized. The spare capacity may not be, and is
/// lent out only as `MaybeUninit<u8>`.
///
/// Writers move `end` right: [`commit`](Self::commit),
/// [`fill_with`](Self::fill_with) and
/// [`extend_from_slice`](Self::extend_from_slice).
/// [`consume`](Self::consume) moves `head` right. A refused operation changes
/// nothing.
///
/// The trait is sealed. Callers write `unsafe` code over its methods, for
/// example [`spare_mut`](Self::spare_mut) followed by
/// [`commit`](Self::commit), so the window's contract must hold for every
/// implementation, and only this crate's do.
pub trait BufLease: sealed::Sealed {
  /// The buffer's capacity, in bytes: the consumed prefix, the data and the
  /// spare capacity together.
  fn capacity(&self) -> usize;

  /// The data's length, in bytes: `end - head`.
  fn len(&self) -> usize;

  /// Whether the window holds no data.
  fn is_empty(&self) -> bool;

  /// The spare capacity's length, in bytes: `cap - end`, the most that one
  /// write can append.
  fn spare_len(&self) -> usize;

  /// The data, `[head, end)`.
  fn data(&self) -> &[u8];

  /// The data, `[head, end)`, writable in place.
  fn data_mut(&mut self) -> &mut [u8];

  /// The spare capacity, `[end, cap)`, which may be uninitialized.
  ///
  /// Bytes written here become data only through [`commit`](Self::commit).
  fn spare_mut(&mut self) -> &mut [MaybeUninit<u8>];

  /// Appends the first `n` bytes of the spare capacity to the data, for a
  /// writer that reports only a count, such as `recv`.
  ///
  /// # Errors
  ///
  /// [`LeaseError::NoSpace`] when `n` is above [`spare_len`](Self::spare_len).
  ///
  /// # Safety
  ///
  /// The first `n` bytes of the current spare capacity, `[end, end + n)`, must be initialized.
  /// An `n` beyond the spare is refused with `NoSpace`, and nothing changes.
  unsafe fn commit(&mut self, n: usize) -> Result<(), LeaseError>;

  /// Lends the spare capacity to `f`, and appends to the data the prefix of
  /// it that `f` returns, initialized. Returns how many bytes it appended.
  ///
  /// Commits `ret.len()` only if `ret.as_ptr() == spare_start && ret.len() <= spare_len`,
  /// both captured before `f` runs. Anything else commits nothing; a slice that fails it is `Detached`.
  ///
  /// This is the safe meeting point for encoders of the shape
  /// `encode(.., &mut [MaybeUninit<u8>]) -> Result<&mut [u8], E>`.
  ///
  /// # Errors
  ///
  /// [`FillError::Inner`] with the error `f` returned, and
  /// [`FillError::Detached`] when the slice it returned fails the test above.
  /// Neither commits a byte, and neither does an `f` that unwinds.
  fn fill_with<E, F>(&mut self, f: F) -> Result<usize, FillError<E>>
  where
    F: for<'a> FnOnce(&'a mut [MaybeUninit<u8>]) -> Result<&'a mut [u8], E>;

  /// Appends a copy of `src` to the data.
  ///
  /// # Errors
  ///
  /// [`LeaseError::NoSpace`] when `src` is longer than
  /// [`spare_len`](Self::spare_len).
  fn extend_from_slice(&mut self, src: &[u8]) -> Result<(), LeaseError>;

  /// Drops the first `n` bytes of the data by moving `head` right, without
  /// touching a byte. When the data empties, the window rewinds, so the whole
  /// capacity is spare again.
  ///
  /// # Errors
  ///
  /// [`LeaseError::Underflow`] when `n` is above [`len`](Self::len).
  fn consume(&mut self, n: usize) -> Result<(), LeaseError>;

  /// Moves the data to the start of the buffer, so the consumed prefix
  /// becomes spare capacity.
  fn compact(&mut self);

  /// Empties the window.
  fn clear(&mut self);

  /// Moves the data into a lease with at least `max(min_len, len())`
  /// capacity, and returns that lease. A lease that already has the room may
  /// return itself, after a [`compact`](Self::compact).
  ///
  /// # Errors
  ///
  /// A [`RelocateError`] that holds the lease, untouched, and the reason as a
  /// [`CheckoutError`].
  fn relocate(self, min_len: usize) -> Result<Self, RelocateError<Self>>
  where
    Self: Sized;
}

/// A source of leases.
///
/// The trait is sealed, for the reason [`BufLease`] gives.
pub trait BufPool: sealed::Sealed {
  /// The lease this pool hands out.
  type Lease: BufLease;

  /// A buffer whose capacity is at least `min_len`, for any `min_len`, 0
  /// included.
  ///
  /// # Errors
  ///
  /// [`CheckoutError`] when the request is above the pool's limit, when its
  /// size class has no free slot and the pool does not fall back to the heap
  /// ([`CheckoutError::Exhausted`]), or when the allocator refuses it.
  fn checkout(&self, min_len: usize) -> Result<Self::Lease, CheckoutError>;
}

/// The commit predicate: whether `fill_with` may commit the slice its closure
/// returned.
///
/// `spare_start` and `spare_len` describe the spare capacity lent to the
/// closure, read before it ran. `ret_start` and `ret_len` describe the slice
/// it returned. The slice may be committed only if it starts where the spare
/// starts and is no longer than the spare. It is then a live `&mut [u8]` lying
/// inside the spare, and safe code cannot make a `&mut [u8]` over
/// uninitialized bytes, so its bytes are initialized.
///
/// The start test alone is not enough. When the spare is empty, its start is
/// the first byte past the buffer, which may be the first byte of another
/// live buffer; the length bound refuses a slice of that one.
///
/// It compares addresses and lengths, and reads no memory.
#[cfg(any(feature = "std", feature = "alloc", test))]
#[inline]
pub(crate) fn commit_ok(
  spare_start: *const u8,
  spare_len: usize,
  ret_start: *const u8,
  ret_len: usize,
) -> bool {
  core::ptr::eq(ret_start, spare_start) && ret_len <= spare_len
}

#[cfg(test)]
mod tests;
