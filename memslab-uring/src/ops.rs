//! The operation table.
//!
//! An operation has a slot from the moment it is asked for until its last event
//! is handed out:
//!
//! ```text
//!          its entry is written          its last completion is read
//! Queued ────────────────────────▶ InKernel ────────────────────────▶ Free
//!  │  ▲                               │
//!  │  └───────────────────────────────┘
//!  │            it goes on
//!  │
//!  │ cancelled                  its event is handed out
//!  └───────────▶ Ended ─────────────────────────────────────────────▶ Free
//! ```
//!
//! - **One entry at a time.** A slot has at most one entry in the kernel, taken
//!   or still in the queue of submissions. The next one is written only after
//!   the last completion of the one before was read.
//! - **Only the last completion ends it.** An operation whose entry is in the
//!   kernel ends with that entry's last completion, and in no other way. What
//!   the entry names stays in the slot until then.
//! - **A marked operation never goes on.** A cancel marks it, and so does the
//!   close of its socket. Whatever its completion says, it is not written again.

use memslab::SlabLease;
use rustix::event::PollFlags;

use crate::{
  error::OutOfMemory,
  list::{Link, List, NONE},
  table::reserve,
};

/// Which slot, and which of its tenants.
///
/// The generation moves on when a tenant leaves. So a completion or a handle of
/// an earlier one names nobody.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key {
  pub(crate) index: u32,
  pub(crate) generation: u32,
}

impl Key {
  /// The number that the slot's entry carries.
  #[inline]
  pub(crate) const fn pack(self) -> u64 {
    ((self.generation as u64) << 32) | self.index as u64
  }

  /// The key in a number that came back from the kernel.
  #[inline]
  pub(crate) const fn unpack(number: u64) -> Self {
    Self {
      index: number as u32,
      generation: (number >> 32) as u32,
    }
  }
}

/// What an operation does, and so what its entry says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
  not(any(test, memslab_uring_sim)),
  expect(dead_code, reason = "so far only the tests start operations")
)]
pub(crate) enum Work {
  /// Nothing.
  Nop,
  /// Waits until its socket is ready for `events`. A `standing` one goes on
  /// after each time, until it is cancelled.
  Poll { events: PollFlags, standing: bool },
  /// Reads once from its socket into its lease.
  Read,
}

/// Where an operation is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
  /// The slot has no tenant.
  Free,
  /// The next turn writes its entry.
  Queued,
  /// Its entry is in the kernel, or on the way there.
  InKernel,
  /// It was cancelled while it had no entry. Its event waits to be read.
  Ended,
}

/// How far the kernel's cancel of a marked operation is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cancel {
  /// There is none.
  No,
  /// The next turn that has a slot for it writes it.
  Wanted,
  /// It is in the kernel, or on the way there.
  Sent,
}

/// One slot.
#[derive(Debug)]
pub(crate) struct Op {
  generation: u32,
  state: State,
  marked: bool,
  cancel: Cancel,
  work: Work,
  /// The place of its socket, or [`NONE`].
  socket: u32,
  /// The caller's own number.
  token: u64,
  /// The memory that its entry names.
  lease: Option<SlabLease>,
  /// Its neighbours in the one list that it is in: of the free slots, of the
  /// entries to write, of the cancels to write, or of the events to read.
  queue: Link,
  /// Its neighbours among the operations of its socket.
  siblings: Link,
}

impl Op {
  #[inline]
  pub(crate) const fn state(&self) -> State {
    self.state
  }

  #[inline]
  pub(crate) const fn marked(&self) -> bool {
    self.marked
  }

  #[inline]
  pub(crate) const fn work(&self) -> Work {
    self.work
  }

  #[inline]
  pub(crate) const fn socket(&self) -> u32 {
    self.socket
  }

  #[inline]
  pub(crate) const fn token(&self) -> u64 {
    self.token
  }

  #[inline]
  pub(crate) fn lease_mut(&mut self) -> Option<&mut SlabLease> {
    self.lease.as_mut()
  }
}

#[inline]
fn queue(op: &mut Op) -> &mut Link {
  &mut op.queue
}

#[inline]
fn siblings(op: &mut Op) -> &mut Link {
  &mut op.siblings
}

/// What is left of an operation once its slot is free.
#[derive(Debug)]
pub(crate) struct Over {
  pub(crate) work: Work,
  pub(crate) token: u64,
  pub(crate) lease: Option<SlabLease>,
}

/// The slots, and the lists that run through them.
///
/// While the table is [held](Self::hold), dropping it frees nothing, because the
/// kernel may still use what an operation in flight has named.
#[derive(Debug)]
pub(crate) struct OpTable {
  slots: Vec<Op>,
  /// The slots without a tenant. The last to become free is the first to be
  /// used again, while the cache still has it.
  free: List,
  to_submit: List,
  to_cancel: List,
  ended: List,
  held: bool,
}

impl OpTable {
  /// A table of `len` free slots.
  #[inline]
  pub(crate) fn new(len: u32) -> Result<Self, OutOfMemory> {
    let mut slots = reserve(len)?;
    let mut free = List::EMPTY;
    for index in 0..len {
      if slots.len() == slots.capacity() {
        break;
      }
      slots.push(Op {
        generation: 0,
        state: State::Free,
        marked: false,
        cancel: Cancel::No,
        work: Work::Nop,
        socket: NONE,
        token: 0,
        lease: None,
        queue: Link::NONE,
        siblings: Link::NONE,
      });
      free.push(&mut slots, index, queue);
    }
    Ok(Self {
      slots,
      free,
      to_submit: List::EMPTY,
      to_cancel: List::EMPTY,
      ended: List::EMPTY,
      held: false,
    })
  }

  /// Says whether the kernel may use what the operations name. If it may, a
  /// drop leaks the table with all that is in it.
  #[inline]
  pub(crate) fn hold(&mut self, held: bool) {
    self.held = held;
  }

  /// How many slots there are.
  #[inline]
  pub(crate) fn len(&self) -> u32 {
    self.slots.len() as u32
  }

  /// The slot at `index`, whoever has it.
  #[inline]
  pub(crate) fn at(&self, index: u32) -> Option<&Op> {
    self.slots.get(index as usize)
  }

  /// The operation that `key` names, unless it is over.
  #[inline]
  pub(crate) fn get(&self, key: Key) -> Option<&Op> {
    self
      .at(key.index)
      .filter(|op| op.generation == key.generation && op.state != State::Free)
  }

  #[inline]
  pub(crate) fn at_mut(&mut self, index: u32) -> Option<&mut Op> {
    self.slots.get_mut(index as usize)
  }

  /// The key of the tenant at `index`.
  #[inline]
  pub(crate) fn key(&self, index: u32) -> Option<Key> {
    self.at(index).map(|op| Key {
      index,
      generation: op.generation,
    })
  }

  /// Gives an operation a slot. The next turn writes its entry.
  ///
  /// It joins `of_socket`, the operations of its socket, if it has one.
  /// Without a free slot it returns the lease.
  #[inline]
  pub(crate) fn start(
    &mut self,
    work: Work,
    socket: u32,
    of_socket: Option<&mut List>,
    token: u64,
    lease: Option<SlabLease>,
  ) -> Result<Key, Option<SlabLease>> {
    let Some(index) = self.free.first() else {
      return Err(lease);
    };
    self.free.remove(&mut self.slots, index, queue);
    let Some(op) = self.slots.get_mut(index as usize) else {
      return Err(lease);
    };
    op.state = State::Queued;
    op.marked = false;
    op.cancel = Cancel::No;
    op.work = work;
    op.socket = socket;
    op.token = token;
    op.lease = lease;
    let generation = op.generation;
    if let Some(list) = of_socket {
      list.push(&mut self.slots, index, siblings);
    }
    self.to_submit.push(&mut self.slots, index, queue);
    Ok(Key { index, generation })
  }

  /// The next operation whose entry is to be written.
  #[inline]
  pub(crate) fn next_to_submit(&self) -> Option<u32> {
    self.to_submit.first()
  }

  /// The entry of the operation at `index` was written.
  #[inline]
  pub(crate) fn submitted(&mut self, index: u32) {
    self.to_submit.remove(&mut self.slots, index, queue);
    if let Some(op) = self.slots.get_mut(index as usize) {
      op.state = State::InKernel;
    }
  }

  /// The operation at `index` goes on: its last completion was read, and the
  /// next turn writes another entry for it.
  #[inline]
  pub(crate) fn go_on(&mut self, index: u32) {
    if let Some(op) = self.slots.get_mut(index as usize) {
      op.state = State::Queued;
      self.to_submit.push(&mut self.slots, index, queue);
    }
  }

  /// Marks the operation at `index`, so that it ends.
  ///
  /// Without an entry it ends here. With one, the kernel is asked to cancel it.
  #[inline]
  pub(crate) fn mark(&mut self, index: u32) {
    let Some(op) = self.slots.get_mut(index as usize) else {
      return;
    };
    if op.marked {
      return;
    }
    match op.state {
      State::Free | State::Ended => {}
      State::Queued => {
        op.marked = true;
        op.state = State::Ended;
        self.to_submit.remove(&mut self.slots, index, queue);
        self.ended.push(&mut self.slots, index, queue);
      }
      State::InKernel => {
        op.marked = true;
        op.cancel = Cancel::Wanted;
        self.to_cancel.push(&mut self.slots, index, queue);
      }
    }
  }

  /// Marks every operation of the list `of_socket`.
  #[inline]
  pub(crate) fn mark_all_of(&mut self, of_socket: List) {
    let mut next = of_socket.first();
    while let Some(index) = next {
      self.mark(index);
      next = self
        .at(index)
        .map(|op| op.siblings.after())
        .filter(|&after| after != NONE);
    }
  }

  /// The next operation whose cancel is to be written.
  #[inline]
  pub(crate) fn next_to_cancel(&self) -> Option<u32> {
    self.to_cancel.first()
  }

  /// The cancel of the operation at `index` was written.
  #[inline]
  pub(crate) fn cancel_sent(&mut self, index: u32) {
    self.to_cancel.remove(&mut self.slots, index, queue);
    if let Some(op) = self.slots.get_mut(index as usize) {
      op.cancel = Cancel::Sent;
    }
  }

  /// The kernel's cancel found nothing to cancel. Unless the operation has
  /// ended since, the kernel is asked once more.
  ///
  /// The operation can still be there. The kernel tries some operations again on
  /// its own, and while one waits for that, no cancel finds it.
  #[inline]
  pub(crate) fn cancel_missed(&mut self, key: Key) {
    let Some(op) = self.slots.get_mut(key.index as usize) else {
      return;
    };
    let waits = op.state == State::InKernel && op.cancel == Cancel::Sent;
    if op.generation == key.generation && waits {
      op.cancel = Cancel::Wanted;
      self.to_cancel.push(&mut self.slots, key.index, queue);
    }
  }

  /// The next operation that ended without a completion.
  #[inline]
  pub(crate) fn next_ended(&self) -> Option<u32> {
    self.ended.first()
  }

  /// Takes the operation at `index` out of its slot: its last completion was
  /// read, or it ended without one.
  #[inline]
  pub(crate) fn end(&mut self, index: u32, of_socket: Option<&mut List>) -> Option<Over> {
    let op = self.slots.get_mut(index as usize)?;
    let over = Over {
      work: op.work,
      token: op.token,
      lease: op.lease.take(),
    };
    let (state, cancel) = (op.state, op.cancel);
    op.state = State::Free;
    op.cancel = Cancel::No;
    op.socket = NONE;
    op.generation = op.generation.wrapping_add(1);
    match (state, cancel) {
      (State::Ended, _) => self.ended.remove(&mut self.slots, index, queue),
      (State::Queued, _) => self.to_submit.remove(&mut self.slots, index, queue),
      (State::InKernel, Cancel::Wanted) => self.to_cancel.remove(&mut self.slots, index, queue),
      (State::InKernel | State::Free, _) => {}
    }
    if let Some(list) = of_socket {
      list.remove(&mut self.slots, index, siblings);
    }
    self.free.push_first(&mut self.slots, index, queue);
    Some(over)
  }
}

impl Drop for OpTable {
  #[inline]
  fn drop(&mut self) {
    if self.held {
      core::mem::forget(core::mem::take(&mut self.slots));
    }
  }
}

#[cfg(test)]
mod tests;
