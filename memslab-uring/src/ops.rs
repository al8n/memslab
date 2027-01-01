//! The operation table.
//!
//! An operation has a slot from the moment it is asked for until its last event
//! is handed out:
//!
//! ```text
//!             its entry is written       its last completion is read
//!    Queued ──────────────────────▶ InKernel ─────────────────────▶ Free
//!     │  ▲ ▲                          │ │ │
//!     │  │ └──────────────────────────┘ │ └─────────────┐
//!     │  │        it goes on            │               │ that brings
//!     │  │ a buffer                     │ no buffer     │ something, and
//!     │  │ may be there                 ▼ is left       │ it is marked
//!     │  └───────────────────────── Waiting             │
//!     │                                 │               │
//!     │ marked                   marked │               │
//!     └───────────────────────▶ Ended ◀─┴───────────────┘
//!                                 │
//!                                 └──────────────────────────────▶ Free
//!                                      its last event is handed out
//! ```
//!
//! - **One entry at a time.** A slot has at most one entry in the kernel, taken
//!   or still in the queue of submissions. The next one is written only after
//!   the last completion of the one before was read, and has a number of its own.
//!   So whatever comes for an earlier entry names nobody.
//! - **Only the last completion ends it.** An operation whose entry is in the
//!   kernel ends with that entry's last completion, and in no other way. What
//!   the entry names stays where it is until then.
//! - **A marked operation never goes on.** A cancel marks it, and so does the
//!   close of its socket. Whatever its completion says, it is not written again.

use memslab::MAX_CLASSES;
#[cfg(any(test, memslab_uring_sim))]
use memslab::SlabLease;
#[cfg(any(test, memslab_uring_sim))]
use rustix::event::PollFlags;

use crate::{
  error::OutOfMemory,
  list::{Link, List, NONE},
  table::{Held, reserve},
};

/// Which slot, and which of its tenants, or of their entries: the slot's index in
/// the lower bits, and a generation above it, which moves on with every entry that
/// is over and every tenant that leaves.
///
/// So what names an earlier one names nobody. The generation has 47 bits. Even a
/// slot that moves on every microsecond needs four years to come back to the same
/// one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Key(u64);

impl Key {
  /// How many bits the index has.
  const INDEX: u32 = 17;
  /// How many slots a table can have.
  pub(crate) const SLOTS: u32 = 1 << Self::INDEX;

  /// The first one of the slot at `index`, which is below
  /// [`SLOTS`](Self::SLOTS).
  #[inline]
  pub(crate) const fn first(index: u32) -> Self {
    Self(index as u64)
  }

  /// The slot.
  #[inline]
  pub(crate) const fn index(self) -> u32 {
    self.0 as u32 & (Self::SLOTS - 1)
  }

  /// The slot's next one. After the last generation comes the first.
  #[inline]
  pub(crate) const fn next(self) -> Self {
    Self(self.0.wrapping_add(Self::SLOTS as u64))
  }

  /// The number that the slot's entry carries.
  #[inline]
  pub(crate) const fn pack(self) -> u64 {
    self.0
  }

  /// The key in a number that came back from the kernel.
  #[inline]
  pub(crate) const fn unpack(number: u64) -> Self {
    Self(number)
  }
}

/// What an operation does, and so what its entry says.
///
/// The tests have a few more, the trials: they need no pool, and show what
/// becomes of each single entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Work {
  /// Receives from its socket, again and again, into the buffers of `group`.
  Recv { group: u8 },
  /// Accepts one connection from its socket, a listener. The new socket has its
  /// `place` in the socket table already.
  Accept { place: u32 },
  /// Connects its socket.
  Connect,
  /// Sends on its socket, with one entry after another until all is sent.
  Send,
  /// Nothing.
  #[cfg(any(test, memslab_uring_sim))]
  Nop,
  /// Waits until its socket is ready for `events`. A `standing` one goes on
  /// after each time, until it is cancelled.
  #[cfg(any(test, memslab_uring_sim))]
  Poll { events: PollFlags, standing: bool },
  /// Reads once from its socket into its lease.
  #[cfg(any(test, memslab_uring_sim))]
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
  /// It is a receive, and its group has no buffer for it.
  Waiting,
  /// It is over, and its last event waits to be read. No completion brings that.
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
  /// The key of its tenant, or of the last one. A handle names it.
  key: Key,
  /// The number of its entry, or of the next one that it will have. It is later
  /// than every key and every number that the slot had before.
  entry: Key,
  state: State,
  marked: bool,
  cancel: Cancel,
  work: Work,
  /// The place of its socket, or [`NONE`].
  socket: u32,
  /// The caller's own number.
  token: u64,
  /// How often in a row its entry has ended for no good reason, and has not moved
  /// a byte.
  failures: u8,
  /// The memory that its entry names.
  #[cfg(any(test, memslab_uring_sim))]
  lease: Option<SlabLease>,
  /// Its neighbours in the one list that it is in: of the free slots, of the
  /// entries to write, of the cancels to write, of the receives that wait for a
  /// buffer, or of the events to read.
  queue: Link,
  /// Its neighbours among the operations of its socket.
  siblings: Link,
}

impl Op {
  #[cfg(any(test, memslab_uring_sim))]
  pub(crate) const fn key(&self) -> Key {
    self.key
  }

  #[inline]
  pub(crate) const fn entry(&self) -> Key {
    self.entry
  }

  #[inline]
  pub(crate) const fn marked(&self) -> bool {
    self.marked
  }

  /// Whether the kernel was asked to cancel its entry.
  #[inline]
  pub(crate) const fn cancel_is_sent(&self) -> bool {
    matches!(self.cancel, Cancel::Sent)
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

  #[cfg(any(test, memslab_uring_sim))]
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
  #[cfg(any(test, memslab_uring_sim))]
  pub(crate) lease: Option<SlabLease>,
}

/// The slots, and the lists that run through them.
#[derive(Debug)]
pub(crate) struct OpTable {
  slots: Held<Op>,
  /// The slots without a tenant. The last to become free is the first to be
  /// used again, while the cache still has it.
  free: List,
  to_submit: List,
  to_cancel: List,
  /// The receives that wait for a buffer, for each group, the oldest first.
  waiting: [List; MAX_CLASSES],
  /// Bitmask of groups whose `waiting` list is non-empty.
  waiting_mask: u8,
  /// How many wait in all of them.
  all_waiting: u32,
  ended: List,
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
        key: Key::first(index),
        entry: Key::first(index),
        state: State::Free,
        marked: false,
        cancel: Cancel::No,
        // Nobody asks what a slot without a tenant does.
        work: Work::Recv { group: 0 },
        socket: NONE,
        token: 0,
        failures: 0,
        #[cfg(any(test, memslab_uring_sim))]
        lease: None,
        queue: Link::NONE,
        siblings: Link::NONE,
      });
      free.push(&mut slots, index, queue);
    }
    Ok(Self {
      slots: Held::new(slots),
      free,
      to_submit: List::EMPTY,
      to_cancel: List::EMPTY,
      waiting: [List::EMPTY; MAX_CLASSES],
      waiting_mask: 0,
      all_waiting: 0,
      ended: List::EMPTY,
    })
  }

  /// Says whether the kernel may use what the operations name. If it may, a
  /// drop leaks the table with all that is in it.
  #[inline]
  pub(crate) const fn hold(&mut self, held: bool) {
    self.slots.hold(held);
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
      .at(key.index())
      .filter(|op| op.key == key && op.state != State::Free)
  }

  /// The operation whose entry in the kernel has this `number`.
  #[inline]
  pub(crate) fn with_entry(&self, number: Key) -> Option<&Op> {
    self
      .at(number.index())
      .filter(|op| op.entry == number && op.state == State::InKernel)
  }

  #[cfg(any(test, memslab_uring_sim))]
  pub(crate) fn at_mut(&mut self, index: u32) -> Option<&mut Op> {
    self.slots.get_mut(index as usize)
  }

  /// Gives an operation a slot, if one is free. The next turn writes its entry.
  ///
  /// It joins `of_socket`, the operations of its socket, if it has one.
  #[inline]
  pub(crate) fn start(
    &mut self,
    work: Work,
    socket: u32,
    of_socket: Option<&mut List>,
    token: u64,
  ) -> Option<Key> {
    let index = self.free.first()?;
    self.free.remove(&mut self.slots, index, queue);
    let op = self.slots.get_mut(index as usize)?;
    op.key = op.entry;
    op.state = State::Queued;
    op.marked = false;
    op.cancel = Cancel::No;
    op.work = work;
    op.socket = socket;
    op.token = token;
    op.failures = 0;
    let key = op.key;
    if let Some(list) = of_socket {
      list.push(&mut self.slots, index, siblings);
    }
    self.to_submit.push(&mut self.slots, index, queue);
    Some(key)
  }

  /// Gives the operation at `index` the memory that its entry is to name.
  #[cfg(any(test, memslab_uring_sim))]
  pub(crate) fn give(&mut self, index: u32, lease: Option<SlabLease>) {
    if let Some(op) = self.slots.get_mut(index as usize) {
      op.lease = lease;
    }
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

  /// The last completion of the entry of the operation at `index` was read. So its
  /// number names nobody from now on.
  #[inline]
  pub(crate) fn entry_over(&mut self, index: u32) {
    if let Some(op) = self.slots.get_mut(index as usize) {
      op.entry = op.entry.next();
    }
  }

  /// The operation at `index` goes on: its entry is over, and the next turn writes
  /// another one for it.
  #[inline]
  pub(crate) fn go_on(&mut self, index: u32) {
    if let Some(op) = self.slots.get_mut(index as usize) {
      op.state = State::Queued;
      self.to_submit.push(&mut self.slots, index, queue);
    }
  }

  /// The operation at `index` has brought something with its last completion,
  /// though it is marked. Its last event comes behind that.
  #[inline]
  pub(crate) fn end_later(&mut self, index: u32) {
    let Some(op) = self.slots.get_mut(index as usize) else {
      return;
    };
    op.state = State::Ended;
    if core::mem::replace(&mut op.cancel, Cancel::No) == Cancel::Wanted {
      self.to_cancel.remove(&mut self.slots, index, queue);
    }
    self.ended.push(&mut self.slots, index, queue);
  }

  /// Counts an end of the entry at `index` for no good reason. Returns how many
  /// there were in a row.
  #[inline]
  pub(crate) fn failed(&mut self, index: u32) -> u8 {
    self.slots.get_mut(index as usize).map_or(u8::MAX, |op| {
      op.failures = op.failures.saturating_add(1);
      op.failures
    })
  }

  /// The operation at `index` has received or sent bytes.
  #[inline]
  pub(crate) fn has_moved(&mut self, index: u32) {
    if let Some(op) = self.slots.get_mut(index as usize) {
      op.failures = 0;
    }
  }

  /// Lets the receive at `index`, which has no entry in the kernel, wait for a
  /// buffer of its group, behind those that wait already.
  #[inline]
  pub(crate) fn wait(&mut self, index: u32) {
    let Some(op) = self.slots.get_mut(index as usize) else {
      return;
    };
    let Work::Recv { group } = op.work else {
      return;
    };
    let was_queued = op.state == State::Queued;
    op.state = State::Waiting;
    if was_queued {
      self.to_submit.remove(&mut self.slots, index, queue);
    }
    if let Some(waiting) = self.waiting.get_mut(usize::from(group)) {
      waiting.push(&mut self.slots, index, queue);
      self.all_waiting = self.all_waiting.saturating_add(1);
      self.sync_waiting_mask(group);
    }
  }

  /// Sets or clears `group`'s bit in `waiting_mask` to match whether
  /// `self.waiting[group]` is non-empty.
  #[inline]
  fn sync_waiting_mask(&mut self, group: u8) {
    if let Some(waiting) = self.waiting.get(usize::from(group)) {
      let bit = 1_u8.wrapping_shl(u32::from(group));
      if waiting.is_empty() {
        self.waiting_mask &= !bit;
      } else {
        self.waiting_mask |= bit;
      }
    }
  }

  /// Lets the oldest receives that wait for a buffer of `group` go on, up to
  /// `count` of them. The next turn writes their entries.
  #[inline]
  pub(crate) fn wake(&mut self, group: u8, count: u32) {
    for _ in 0..count {
      let Some(index) = self.first_waiting(group) else {
        return;
      };
      self.leave(group, index);
      self.go_on(index);
    }
  }

  /// The receive that has waited longest for a buffer of `group`.
  #[inline]
  pub(crate) fn first_waiting(&self, group: u8) -> Option<u32> {
    self.waiting.get(usize::from(group))?.first()
  }

  /// Bitmask of groups that have at least one receive waiting for a buffer.
  #[inline]
  pub(crate) const fn waiting_mask(&self) -> u8 {
    self.waiting_mask
  }

  /// Bitmask computed directly from the waiting lists, for model checks.
  #[cfg(any(test, memslab_uring_sim))]
  pub(crate) fn expected_waiting_mask(&self) -> u8 {
    let mut mask = 0_u8;
    for (index, waiting) in self.waiting.iter().enumerate() {
      if !waiting.is_empty() {
        mask |= 1_u8.wrapping_shl(index as u32);
      }
    }
    mask
  }

  /// How many receives wait for a buffer.
  #[inline]
  pub(crate) const fn waiting(&self) -> u32 {
    self.all_waiting
  }

  /// Takes the receive at `index` out of those that wait for a buffer of
  /// `group`.
  #[inline]
  fn leave(&mut self, group: u8, index: u32) {
    if let Some(waiting) = self.waiting.get_mut(usize::from(group)) {
      waiting.remove(&mut self.slots, index, queue);
      self.all_waiting = self.all_waiting.saturating_sub(1);
      self.sync_waiting_mask(group);
    }
  }

  /// Marks the operation at `index`, so that it ends.
  ///
  /// Without an entry it ends here, marked before or not. With one, the kernel is
  /// asked to cancel it, once.
  #[inline]
  pub(crate) fn mark(&mut self, index: u32) {
    let Some(op) = self.slots.get_mut(index as usize) else {
      return;
    };
    match op.state {
      State::Free | State::Ended => {}
      State::InKernel if op.marked => {}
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
      State::Waiting => {
        op.marked = true;
        op.state = State::Ended;
        if let Work::Recv { group } = op.work {
          self.leave(group, index);
        }
        self.ended.push(&mut self.slots, index, queue);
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

  /// Marks the receive in the list `of_socket`. A socket has one at the most.
  #[inline]
  pub(crate) fn mark_receive_of(&mut self, of_socket: List) {
    let mut next = of_socket.first();
    while let Some(index) = next {
      let Some(op) = self.at(index) else {
        return;
      };
      if let Work::Recv { .. } = op.work {
        self.mark(index);
        return;
      }
      next = Some(op.siblings.after()).filter(|&after| after != NONE);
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

  /// The kernel's cancel of the entry `number` found nothing to cancel. Unless that
  /// entry is over by now, the kernel is asked once more.
  ///
  /// The operation can still be there. The kernel tries some operations again on
  /// its own, and while one waits for that, no cancel finds it.
  #[inline]
  pub(crate) fn cancel_missed(&mut self, number: Key) {
    let Some(op) = self.slots.get_mut(number.index() as usize) else {
      return;
    };
    let waits = op.state == State::InKernel && op.cancel == Cancel::Sent;
    if op.entry == number && waits {
      op.cancel = Cancel::Wanted;
      self.to_cancel.push(&mut self.slots, number.index(), queue);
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
      #[cfg(any(test, memslab_uring_sim))]
      lease: op.lease.take(),
    };
    let (state, cancel) = (op.state, op.cancel);
    op.state = State::Free;
    op.cancel = Cancel::No;
    op.socket = NONE;
    // It may never have had an entry, and its key names nobody all the same.
    op.entry = op.entry.next();
    match (state, cancel) {
      (State::Ended, _) => self.ended.remove(&mut self.slots, index, queue),
      (State::Queued, _) => self.to_submit.remove(&mut self.slots, index, queue),
      (State::Waiting, _) => {
        if let Work::Recv { group } = over.work {
          self.leave(group, index);
        }
      }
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

#[cfg(test)]
mod tests;
