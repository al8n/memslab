//! What is being sent.
//!
//! The bytes of a send lie at the index of its operation's slot, from the moment
//! that it is asked for until its last event. The kernel reads them for as long as
//! the operation has an entry. They lie on the heap or in a slot of a pool, so
//! they stay where they are when the table is touched, and nobody writes to them.
//! Only bytes that are shared have other readers.

use memslab::{SharedLease, SlabLease};

use crate::{
  error::OutOfMemory,
  ring::RxBuf,
  table::{Held, reserve},
};

/// The most bytes that one entry sends. The kernel takes no more than 2 GiB at
/// once.
const MOST: usize = 1 << 30;

/// Bytes to send. The ring keeps their memory until the kernel has read them.
#[derive(Debug)]
#[non_exhaustive]
pub enum TxBuf {
  /// A lease of a pool, whose data is sent. [`Event::Sent`](crate::Event::Sent)
  /// gives it back.
  Lease(SlabLease),
  /// One of the readers of a lease that was
  /// [shared](memslab::SlabLease::into_shared): so one message goes to many
  /// connections, with a clone for each. [`Event::Sent`](crate::Event::Sent) gives
  /// it back, and the slot returns to its pool with the last of them.
  Shared(SharedLease),
  /// A buffer that was received. When its bytes are sent, the ring
  /// [recycles](crate::Ring::recycle) it, and gives nothing back.
  Received(RxBuf),
  /// A vector. [`Event::Sent`](crate::Event::Sent) gives it back, so that its
  /// memory can be used again.
  Vec(Vec<u8>),
}

impl TxBuf {
  /// The bytes.
  #[inline]
  pub fn data(&self) -> &[u8] {
    match self {
      Self::Lease(lease) => lease.data(),
      Self::Shared(lease) => lease.data(),
      Self::Received(buf) => buf.data(),
      Self::Vec(vec) => vec,
    }
  }
}

impl From<SlabLease> for TxBuf {
  #[inline]
  fn from(lease: SlabLease) -> Self {
    Self::Lease(lease)
  }
}

impl From<SharedLease> for TxBuf {
  #[inline]
  fn from(lease: SharedLease) -> Self {
    Self::Shared(lease)
  }
}

impl From<RxBuf> for TxBuf {
  #[inline]
  fn from(buf: RxBuf) -> Self {
    Self::Received(buf)
  }
}

impl From<Vec<u8>> for TxBuf {
  #[inline]
  fn from(vec: Vec<u8>) -> Self {
    Self::Vec(vec)
  }
}

/// One send, or a free place.
#[derive(Debug)]
struct Outgoing {
  bytes: Option<TxBuf>,
  /// How many of them the kernel has taken.
  sent: usize,
}

/// What became of the bytes that an entry named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Progress {
  /// All bytes of the send are sent.
  Done,
  /// Some are left.
  More,
  /// The kernel cannot have taken so many.
  Impossible,
}

/// The sends of all operations.
#[derive(Debug)]
pub(crate) struct Sends(Held<Outgoing>);

impl Sends {
  /// How many bytes the place of one operation takes.
  pub(crate) const PLACE: usize = size_of::<Outgoing>();

  /// Places for `len` operations.
  #[inline]
  pub(crate) fn new(len: u32) -> Result<Self, OutOfMemory> {
    let mut sends = reserve(len)?;
    for _ in 0..len {
      if sends.len() == sends.capacity() {
        break;
      }
      sends.push(Outgoing {
        bytes: None,
        sent: 0,
      });
    }
    Ok(Self(Held::new(sends)))
  }

  /// Says whether the kernel may read any of the bytes. If it may, a drop leaks
  /// them all.
  #[inline]
  pub(crate) const fn hold(&mut self, held: bool) {
    self.0.hold(held);
  }

  /// Keeps the bytes that the operation at `index` sends.
  #[inline]
  pub(crate) fn keep(&mut self, index: u32, bytes: TxBuf) {
    if let Some(send) = self.0.get_mut(index as usize) {
      *send = Outgoing {
        bytes: Some(bytes),
        sent: 0,
      };
    }
  }

  /// What the next entry of the operation at `index` sends: where its bytes start,
  /// and how many there are.
  #[inline]
  pub(crate) fn rest(&self, index: u32) -> Option<(*const u8, u32)> {
    let send = self.0.get(index as usize)?;
    let bytes = send.bytes.as_ref()?.data();
    let rest = bytes.get(send.sent..)?;
    // CANARY: every entry sends from the start.
    let from = if cfg!(memslab_uring_canary_short) {
      bytes
    } else {
      rest
    };
    Some((from.as_ptr(), rest.len().min(MOST) as u32))
  }

  /// Notes that the kernel has taken `count` more bytes of the send at `index`.
  #[inline]
  pub(crate) fn took(&mut self, index: u32, count: u32) -> Progress {
    let Some(send) = self.0.get_mut(index as usize) else {
      return Progress::Impossible;
    };
    let len = send.bytes.as_ref().map_or(0, |bytes| bytes.data().len());
    match len.checked_sub(send.sent.saturating_add(count as usize)) {
      None => Progress::Impossible,
      Some(left) => {
        send.sent = len.saturating_sub(left);
        if left == 0 {
          Progress::Done
        } else {
          Progress::More
        }
      }
    }
  }

  /// Takes the bytes of the send at `index` out, and says how many of them were
  /// sent.
  #[inline]
  pub(crate) fn take(&mut self, index: u32) -> Option<(TxBuf, usize)> {
    let send = self.0.get_mut(index as usize)?;
    Some((send.bytes.take()?, send.sent))
  }
}

#[cfg(test)]
mod tests;
