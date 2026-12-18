//! [`ScratchSlab`]: a reusable per-worker scratch buffer with bump scopes and
//! an optional wipe, written in safe code.
//!
//! # Static allocation
//!
//! [`ScratchSlab::new`] allocates once and zeroes once (or makes no allocation
//! for length `0`), and nothing after it allocates or frees: `scope` and
//! `take` split the buffer in place, `try_borrow` checks a `RefCell`, and
//! wipes zeroize in place. Exhaustion is a refusal (`None` from
//! [`ScratchScope::take`], [`ScratchBusy`] from [`ScratchSlab::try_borrow`]),
//! and every view is `&mut [u8]`, so no caller can resize the buffer.
//!
//! # The wipe points
//!
//! The high-water mark moves whatever [`ScratchSlab::with_wipe`] is set to;
//! the wipe runs only when it is on. While a [`ScratchGuard`] is live, the
//! slab's mark stands at `len()`, so even a forgotten guard wipes the whole
//! buffer on the slab's next exclusive access or drop.
//!
//! | Access | Wipes, when on | The mark afterwards |
//! |---|---|---|
//! | `ScratchSlab::scope` | the slab's `[0, mark)` | `0`, then raised by its takes |
//! | `ScratchSlab::get_mut` | the slab's `[0, mark)` | `len()` |
//! | `ScratchSlab::try_borrow`, on success | the slab's `[0, mark)` | `len()` while the guard is out, reset to `0` on guard drop; guard's is `0`, `dirty` is `false` |
//! | dropping a `ScratchSlab` | the slab's `[0, mark)` | — |
//! | `ScratchGuard::scope`, `Deref` | nothing | the guard's, raised by its takes |
//! | `ScratchGuard` `DerefMut` | nothing | `dirty = true` |
//! | dropping a `ScratchGuard` | the whole buffer if `dirty`, else the guard's `[0, mark)` | slab's mark reset to `0` |
//! | a refused `take`; a busy `try_borrow` | nothing | unchanged |

use core::{
  cell::{Cell, RefCell, RefMut},
  fmt, mem,
  ops::{Deref, DerefMut},
};
use std::vec::Vec;

use zeroize::Zeroize;

use crate::{AllocFailed, CheckoutError, ScratchBusy};

/// Wipes `[0, mark)` of `buf`.
#[inline]
fn wipe_prefix(buf: &mut [u8], mark: usize) {
  if let Some(prefix) = buf.get_mut(..mark.min(buf.len())) {
    prefix.zeroize();
  }
}

/// A reusable per-worker scratch buffer, zeroed once at construction, with
/// bump scopes and an optional wipe.
///
/// It is `Send` and `!Sync`, intended to be built at startup and moved to its
/// worker thread. Its `Debug` never borrows the inner `RefCell` and prints no
/// buffer byte.
pub struct ScratchSlab {
  buf: RefCell<Vec<u8>>,
  len: usize,
  mark: Cell<usize>,
  wipe: bool,
}

impl ScratchSlab {
  /// Builds a zero-filled scratch buffer of `len` bytes, with the wipe off by
  /// default.
  ///
  /// For `len == 0`, this makes no allocation.
  ///
  /// # Errors
  ///
  /// [`CheckoutError::Alloc`] when the allocator refuses `len` bytes.
  #[inline]
  pub fn new(len: usize) -> Result<Self, CheckoutError> {
    let mut buf = Vec::new();
    if buf.try_reserve_exact(len).is_err() {
      return Err(CheckoutError::Alloc(AllocFailed::new(len)));
    }
    // The capacity is reserved, so `resize` cannot allocate. The guard states
    // the condition in `resize`'s own growth terms so the optimizer drops the
    // growth path.
    if buf.capacity() < len {
      return Err(CheckoutError::Alloc(AllocFailed::new(len)));
    }
    buf.resize(len, 0);
    Ok(Self {
      buf: RefCell::new(buf),
      len,
      mark: Cell::new(0),
      wipe: false,
    })
  }

  /// Whether subsequent exclusive accesses and drops zeroize what was used.
  #[inline]
  #[must_use]
  pub fn with_wipe(mut self, on: bool) -> Self {
    self.wipe = on;
    self
  }

  /// The buffer's fixed length, in bytes. This answers even while a
  /// [`ScratchGuard`] is live.
  #[inline]
  pub fn len(&self) -> usize {
    self.len
  }

  /// Whether the buffer has length `0`.
  #[inline]
  pub fn is_empty(&self) -> bool {
    self.len == 0
  }

  /// Exclusive access to the whole buffer.
  ///
  /// When the wipe is on, this zeroizes `[0, mark)` first. Because the whole
  /// buffer is handed out mutably, it sets the mark to [`len`](Self::len()).
  #[inline]
  pub fn get_mut(&mut self) -> &mut [u8] {
    let buf = self.buf.get_mut();
    if self.wipe {
      wipe_prefix(buf, self.mark.get());
    }
    self.mark.set(self.len);
    buf.as_mut_slice()
  }

  /// Opens a bump scope over the whole buffer.
  ///
  /// When the wipe is on, this zeroizes `[0, mark)` first. It resets the mark
  /// to `0`, and each [`ScratchScope::take`] raises it.
  #[inline]
  pub fn scope(&mut self) -> ScratchScope<'_> {
    let buf = self.buf.get_mut();
    if self.wipe {
      wipe_prefix(buf, self.mark.get());
    }
    self.mark.set(0);
    ScratchScope {
      rest: buf.as_mut_slice(),
      taken: 0,
      mark: &self.mark,
    }
  }

  /// Attempts to borrow the buffer dynamically for shared callers.
  ///
  /// On success, if the wipe is on, `[0, mark)` is zeroized first, and the
  /// slab's mark is raised to `len()` until the returned [`ScratchGuard`]
  /// drops. A busy call returns [`ScratchBusy`] and touches nothing.
  ///
  /// # Errors
  ///
  /// [`ScratchBusy`] when another [`ScratchGuard`] is already alive.
  #[inline]
  pub fn try_borrow(&self) -> Result<ScratchGuard<'_>, ScratchBusy> {
    let mut buf = self.buf.try_borrow_mut().map_err(|_| ScratchBusy)?;
    if self.wipe {
      wipe_prefix(&mut buf, self.mark.get());
    }
    self.mark.set(self.len);
    Ok(ScratchGuard {
      buf,
      slab_mark: &self.mark,
      mark: Cell::new(0),
      dirty: false,
      wipe: self.wipe,
    })
  }
}

impl Drop for ScratchSlab {
  #[inline]
  fn drop(&mut self) {
    if self.wipe {
      wipe_prefix(self.buf.get_mut(), self.mark.get());
    }
  }
}

impl fmt::Debug for ScratchSlab {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("ScratchSlab")
      .field("len", &self.len)
      .field("mark", &self.mark.get())
      .field("wipe", &self.wipe)
      .finish()
  }
}

/// An active dynamic borrow of a [`ScratchSlab`].
///
/// Implements [`Deref`] and [`DerefMut`] to `[u8]` (never `Vec<u8>`), and
/// [`ScratchGuard::scope`] for disjoint sub-slices. Its `Drop` wipes the
/// whole buffer if `DerefMut` was used, or `[0, mark)` otherwise (when the
/// slab's wipe was on when borrowed), and resets the slab's mark to `0`.
pub struct ScratchGuard<'a> {
  buf: RefMut<'a, Vec<u8>>,
  slab_mark: &'a Cell<usize>,
  mark: Cell<usize>,
  dirty: bool,
  wipe: bool,
}

impl ScratchGuard<'_> {
  /// Opens a bump scope over the borrowed buffer.
  ///
  /// This does not wipe or reset the guard's mark; multiple scopes on one
  /// guard keep the highest mark reached across all of them.
  #[inline]
  pub fn scope(&mut self) -> ScratchScope<'_> {
    ScratchScope {
      rest: self.buf.as_mut_slice(),
      taken: 0,
      mark: &self.mark,
    }
  }
}

impl Deref for ScratchGuard<'_> {
  type Target = [u8];

  #[inline]
  fn deref(&self) -> &[u8] {
    self.buf.as_slice()
  }
}

impl DerefMut for ScratchGuard<'_> {
  #[inline]
  fn deref_mut(&mut self) -> &mut [u8] {
    self.dirty = true;
    self.buf.as_mut_slice()
  }
}

impl Drop for ScratchGuard<'_> {
  #[inline]
  fn drop(&mut self) {
    if self.wipe {
      if self.dirty {
        self.buf.as_mut_slice().zeroize();
      } else {
        wipe_prefix(&mut self.buf, self.mark.get());
      }
    }
    self.slab_mark.set(0);
  }
}

impl fmt::Debug for ScratchGuard<'_> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("ScratchGuard")
      .field("len", &self.buf.len())
      .field("mark", &self.mark.get())
      .field("dirty", &self.dirty)
      .field("wipe", &self.wipe)
      .finish()
  }
}

/// A bump-allocating scope over a [`ScratchSlab`] or [`ScratchGuard`].
///
/// Each [`take`](Self::take) yields a disjoint `&'a mut [u8]` that may outlive
/// the scope value, and raises the owner's high-water mark so the owner can
/// wipe at its next exclusive access or drop.
pub struct ScratchScope<'a> {
  rest: &'a mut [u8],
  taken: usize,
  mark: &'a Cell<usize>,
}

impl<'a> ScratchScope<'a> {
  /// Splits `n` bytes from the front of the remaining buffer, returning `None`
  /// without changing state if fewer than `n` bytes remain.
  #[inline]
  pub fn take(&mut self, n: usize) -> Option<&'a mut [u8]> {
    if n > self.rest.len() {
      return None;
    }
    let rest = mem::take(&mut self.rest);
    let (head, tail) = rest.split_at_mut_checked(n)?;
    self.rest = tail;
    self.taken = self.taken.saturating_add(n);
    if self.taken > self.mark.get() {
      self.mark.set(self.taken);
    }
    Some(head)
  }

  /// Bytes still available in this scope.
  #[inline]
  pub fn remaining(&self) -> usize {
    self.rest.len()
  }
}

impl fmt::Debug for ScratchScope<'_> {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("ScratchScope")
      .field("taken", &self.taken)
      .field("remaining", &self.rest.len())
      .field("mark", &self.mark.get())
      .finish()
  }
}

#[cfg(test)]
mod tests;
