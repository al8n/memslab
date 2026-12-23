//! [`SharedLease`]: the data of one slot, for several readers.
//!
//! This module is a part of the lease capsule, and its fields are private to it.
//! It takes a [`SlabLease`] apart into shares of its slot, and puts the lease
//! together again from the last of them.
//!
//! **U0 for shares.** While a `SharedLease` lives, the bytes `[0, cap)` of its slot
//! stay allocated, and nobody writes to them:
//! - [`SlabLease::into_shared`] takes the slot's one lease by value. So nobody is
//!   left who could write, and a shared lease lends its bytes for reading alone;
//! - `slab/arena.rs` promises that the slot is free again, or another lease's, only
//!   after its last `Share` has come back (I5);
//! - the `Rc` keeps alive the `PoolInner` whose `Arenas` own the slot's arena.
//!
//! The window is that of the lease when it was shared, and no method writes `head`,
//! `end` or `hwm`. So W1 and W2 go on to hold.
//!
//! Each `unsafe` operation sits in a block of its own, both in `data`:
//! - U20: `ptr.add(head)`. `head <= end <= cap` (W1), so the result lies inside, or
//!   one past, the slot;
//! - U21: `from_raw_parts(ptr + head, end - head)`. The bytes are initialized (W2),
//!   and nobody writes to them.
//!
//! The drop of the last share makes the [`SlabLease`] again, with the same window.
//! Its own drop then wipes, if the pool asks for that, and gives the slot back.

use core::{fmt, mem, slice};
use std::rc::Rc;

use super::{Backing, PoolInner, SlabLease};
use crate::slab::arena::Share;

/// The data of a [`SlabLease`], for several readers.
///
/// A clone is one more reader of the same bytes. It copies none of them, and it
/// allocates nothing. So one message can be on its way to many connections at once.
/// The slot goes back to its pool with the last of the readers.
///
/// Nobody can change the bytes any more. Like a lease, it keeps its pool's arenas
/// alive, and it is neither `Send` nor `Sync`. Its `Debug` prints the offsets, never
/// a byte.
///
/// A slot that has had 4,294,967,295 readers at once never goes back to its pool:
/// that is as far as the pool counts.
#[must_use = "dropping the last share of a slot returns its memory at once"]
pub struct SharedLease {
  /// The slot. `None` stands for a slot that is not of `pool`, which cannot be, and
  /// for one that `drop` has taken.
  share: Option<Share>,
  /// Where the data starts: `head <= end` (W1).
  head: u32,
  /// Where the data ends: `end <= hwm` (W1).
  end: u32,
  /// The highest `end` that the lease has had, which bounds the wipe.
  hwm: u32,
  /// What keeps the arenas alive, and whose settings the last share follows. It is
  /// declared last, so it drops after every other field.
  pool: Rc<PoolInner>,
}

impl SlabLease {
  /// The data of this lease, for several readers, such as a message that goes to
  /// many connections. Nobody can change it any more.
  ///
  /// It allocates nothing: the pool has a count of readers for each of its slots.
  ///
  /// ```rust
  /// use memslab::{LocalSlabPool, PoolConfig};
  ///
  /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
  /// let pool = LocalSlabPool::new(PoolConfig::new())?;
  /// let mut lease = pool.checkout(100)?;
  /// lease.extend_from_slice(b"for everybody")?;
  /// let message = lease.into_shared().expect("a lease of a slot");
  /// let copies: Vec<_> = (0..3).map(|_| message.clone()).collect();
  /// drop(message);
  /// assert!(copies.iter().all(|copy| copy.data() == b"for everybody"));
  /// # Ok(())
  /// # }
  /// ```
  ///
  /// # Errors
  ///
  /// This lease, untouched, when it is heap-backed: nothing counts the readers of a
  /// heap buffer.
  #[inline]
  pub fn into_shared(mut self) -> Result<SharedLease, SlabLease> {
    let Backing::Slab(_, class) = self.backing else {
      return Err(self);
    };
    let Backing::Slab(slot, _) = mem::replace(&mut self.backing, Backing::Detached) else {
      return Err(self);
    };
    match self.pool.arenas.share(slot, class) {
      // This lease is detached now, so its drop touches no byte.
      Ok(share) => Ok(SharedLease {
        share: Some(share),
        head: self.head,
        end: self.end,
        hwm: self.hwm,
        pool: Rc::clone(&self.pool),
      }),
      // Unreachable: the slot is of this pool, and nobody has shared it.
      Err(slot) => {
        self.backing = Backing::Slab(slot, class);
        Err(self)
      }
    }
  }
}

impl SharedLease {
  /// The data.
  #[inline]
  pub fn data(&self) -> &[u8] {
    let Some(share) = &self.share else {
      return &[];
    };
    let (Ok(head), Ok(len)) = (
      usize::try_from(self.head),
      usize::try_from(self.end.saturating_sub(self.head)),
    ) else {
      return &[];
    };
    // SAFETY: U20. `head <= end <= cap` (W1), so `ptr + head` lies inside, or one
    // past, the slot, which stays allocated while this share of it is out (U0).
    let start = unsafe { share.ptr().add(head) };
    // SAFETY: U21. `[head, end)` lies inside the slot (W1), and is initialized (W2).
    // Nobody writes to it while this share is out, and it is out while the slice
    // lives, which borrows this lease (U0).
    unsafe { slice::from_raw_parts(start.as_ptr(), len) }
  }
}

impl Clone for SharedLease {
  /// One more reader of the same bytes.
  #[inline]
  fn clone(&self) -> Self {
    let share = self.share.as_ref();
    Self {
      share: share.and_then(|share| self.pool.arenas.share_again(share)),
      head: self.head,
      end: self.end,
      hwm: self.hwm,
      pool: Rc::clone(&self.pool),
    }
  }
}

impl Drop for SharedLease {
  #[inline]
  fn drop(&mut self) {
    let last = self
      .share
      .take()
      .and_then(|share| self.pool.arenas.unshare(share));
    if let Some((slot, class)) = last {
      // The slot is this lease's alone again (I5), and `pool` is the one that it
      // was popped from. The window is the one that `into_shared` found.
      drop(SlabLease {
        base: slot.ptr(),
        head: self.head,
        end: self.end,
        cap: slot.len(),
        hwm: self.hwm,
        backing: Backing::Slab(slot, class),
        pool: Rc::clone(&self.pool),
      });
    }
  }
}

impl fmt::Debug for SharedLease {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("SharedLease")
      .field("slot", &self.share.as_ref().map(Share::id))
      .field("head", &self.head)
      .field("end", &self.end)
      .field("hwm", &self.hwm)
      .field("zeroize", &self.pool.zeroize_on_return())
      .finish()
  }
}

#[cfg(test)]
mod tests;
