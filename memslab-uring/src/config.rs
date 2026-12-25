//! How large a ring is. Every number is fixed before the ring is created.

use core::mem::size_of;
use std::os::fd::OwnedFd;

use memslab::LocalSlabPool;
use rustix::io_uring::io_uring_sqe;

use crate::{
  addresses::Addresses,
  driver::RESERVED,
  error::{RingConfigError, TooManyCompletions},
  groups::Groups,
  instance::Sizes,
  ops::{Key, Op},
  queue::Completion,
  sends::Sends,
  sockets::Place,
};

/// The most completions that one queue holds: the kernel's own limit.
const MAX_COMPLETIONS: u32 = 65_536;

/// The most submissions that one queue holds: the kernel's own limit.
const MAX_SUBMISSIONS: u32 = 32_768;

/// The most receive buffers that one group lends to the kernel: the largest
/// ring of buffers that the kernel accepts.
const MAX_RX: u32 = 32_768;

/// The submission queue's length, unless the configuration says otherwise. A
/// larger one saves few system calls, and walks out of the cache.
const DEFAULT_SQ: u32 = 256;

/// The receive buffers of each group, unless the configuration says otherwise.
const DEFAULT_RX: u32 = 256;

/// How large a ring is: how many operations, sockets and receive buffers it
/// holds at once.
///
/// It is plain data, checked by [`resolve`](Self::resolve). A ring allocates for
/// all of it when it is created, and nothing afterwards. At a limit, the
/// operation that finds no room is refused, and gives back what it was given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RingConfig {
  ops: u32,
  sockets: u32,
  rx: u32,
  sq: Option<u32>,
}

impl RingConfig {
  /// A ring for `ops` operations in flight and `sockets` sockets.
  ///
  /// Count two operations for each connection, one that receives and one that
  /// sends, and add those that accept and connect. Count the listeners among the
  /// sockets.
  #[inline]
  pub const fn new(ops: u32, sockets: u32) -> Self {
    Self {
      ops,
      sockets,
      rx: DEFAULT_RX,
      sq: None,
    }
  }

  /// How many receive buffers each size class of the pool lends to the kernel:
  /// a power of two, by default 256.
  ///
  /// It has to cover what arrives between two turns, not every connection. The
  /// kernel takes the buffers in turn, so with many of them each message lands
  /// in memory that has left the cache.
  #[inline]
  #[must_use]
  pub const fn with_rx(self, rx: u32) -> Self {
    Self { rx, ..self }
  }

  /// How many operations one system call submits: by default 256, or as many as
  /// there are, if that is less. The kernel rounds it up to a power of two.
  #[inline]
  #[must_use]
  pub const fn with_sq(self, sq: u32) -> Self {
    Self {
      sq: Some(sq),
      ..self
    }
  }

  /// The operations in flight.
  #[inline]
  pub const fn ops(&self) -> u32 {
    self.ops
  }

  /// The sockets.
  #[inline]
  pub const fn sockets(&self) -> u32 {
    self.sockets
  }

  /// The receive buffers that each size class lends to the kernel.
  #[inline]
  pub const fn rx(&self) -> u32 {
    self.rx
  }

  /// Checks the numbers, and derives the rest, for a ring that receives into
  /// slots of `rx`. It creates nothing.
  ///
  /// # Errors
  ///
  /// Says which number is outside its range. The numbers have to fit into the
  /// kernel's largest completion queue together
  /// ([`RingConfigError::Completions`]), which allows about 32,000 connections.
  #[inline]
  pub fn resolve(&self, rx: &LocalSlabPool) -> Result<ResolvedRing, RingConfigError> {
    self.resolve_for(rx.classes().len())
  }

  /// The same, for a receive pool with so many size classes.
  #[inline]
  pub(crate) const fn resolve_for(&self, classes: usize) -> Result<ResolvedRing, RingConfigError> {
    if self.ops == 0 {
      return Err(RingConfigError::NoOps);
    }
    if self.sockets == 0 {
      return Err(RingConfigError::NoSockets);
    }
    if self.sockets > Key::SLOTS {
      return Err(RingConfigError::TooManySockets(self.sockets));
    }
    if !self.rx.is_power_of_two() || self.rx > MAX_RX {
      return Err(RingConfigError::Rx(self.rx));
    }
    let submissions = match self.sq {
      Some(sq) => sq,
      None if self.ops < DEFAULT_SQ => self.ops,
      None => DEFAULT_SQ,
    };
    if submissions == 0 || submissions > MAX_SUBMISSIONS {
      return Err(RingConfigError::Sq(submissions));
    }

    // Everything that completes has a slot, and a slot has at most one entry in
    // the kernel. The entry's last completion is read before the next entry is
    // submitted. Every other completion carries a lent buffer, which is lent
    // again only after it is read. So no more than this wait to be read.
    let waiting = (self.ops as u64)
      .saturating_add(RESERVED as u64)
      .saturating_add((self.rx as u64).saturating_mul(classes as u64));
    if waiting > MAX_COMPLETIONS as u64 {
      let too_many = TooManyCompletions::new(waiting, MAX_COMPLETIONS);
      return Err(RingConfigError::Completions(too_many));
    }
    // Both fit, since the sum is at most 65,536 and the queue of submissions at
    // most half of that.
    let completions = (waiting as u32).next_power_of_two();
    let submissions = submissions.next_power_of_two();
    Ok(ResolvedRing {
      ops: self.ops,
      sockets: self.sockets,
      rx: self.rx,
      classes,
      sizes: Sizes {
        submissions,
        completions: if completions < submissions {
          submissions
        } else {
          completions
        },
      },
      waiting: waiting as u32,
    })
  }
}

/// A [`RingConfig`] whose numbers fit, with what follows from them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedRing {
  ops: u32,
  sockets: u32,
  rx: u32,
  /// How many size classes the receive pool has.
  classes: usize,
  sizes: Sizes,
  /// The most completions that can wait to be read.
  waiting: u32,
}

impl ResolvedRing {
  /// The operations in flight.
  #[inline]
  pub const fn ops(&self) -> u32 {
    self.ops
  }

  /// The sockets.
  #[inline]
  pub const fn sockets(&self) -> u32 {
    self.sockets
  }

  /// The receive buffers that each size class lends to the kernel.
  #[inline]
  pub const fn rx(&self) -> u32 {
    self.rx
  }

  /// The length of the submission queue.
  #[inline]
  pub const fn submissions(&self) -> u32 {
    self.sizes.submissions
  }

  /// The length of the completion queue. It cannot overflow: it holds every
  /// completion that the ring can have in flight.
  #[inline]
  pub const fn completions(&self) -> u32 {
    self.sizes.completions
  }

  #[inline]
  pub(crate) const fn sizes(&self) -> Sizes {
    self.sizes
  }

  /// The most completions that can wait to be read at once.
  #[cfg(any(test, memslab_uring_sim))]
  pub(crate) const fn waiting(&self) -> u32 {
    self.waiting
  }

  /// The memory that the ring's tables and queues take, in bytes.
  ///
  /// The receive buffers belong to the pool, and count there. The queues, and
  /// the memory in which buffers are lent, are rounded up to whole pages, and the
  /// kernel keeps a record of its own for each operation in flight. Neither is
  /// counted.
  #[inline]
  pub fn footprint(&self) -> usize {
    let bytes = |count: u32, size: usize| (count as usize).saturating_mul(size);
    let op = size_of::<Op>()
      .saturating_add(Addresses::FIELD)
      .saturating_add(Sends::PLACE);
    bytes(self.ops, op)
      .saturating_add(bytes(self.sockets, size_of::<Place<OwnedFd>>()))
      .saturating_add(bytes(self.rx, Groups::PLACE).saturating_mul(self.classes))
      .saturating_add(bytes(self.sizes.submissions, size_of::<io_uring_sqe>()))
      .saturating_add(bytes(self.sizes.completions, size_of::<Completion>()))
  }
}

#[cfg(test)]
mod tests;
