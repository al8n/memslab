//! The ring itself, over any kernel.
//!
//! # Who may touch what
//!
//! The kernel works on memory while our code does something else. These rules
//! keep the two apart:
//!
//! 1. **The ring owns what an entry names.** It moves into the operation's slot
//!    before the entry is written, and out again after the entry's last
//!    completion was read. Nobody has another way to it meanwhile.
//! 2. **The ring has no reference to it.** All of it lies on the heap or in a
//!    mapping, and none of it in the ring's own fields, so no `&mut` covers it.
//! 3. **Entries are written in `turn` alone,** from the operation table. So an
//!    operation that was cancelled before leaves none behind.
//! 4. **The completion queue has a place for everything.** Each slot has at most
//!    one entry in the kernel, so there is at most one last completion for each
//!    slot, and every other completion carries a buffer that is lent again only
//!    after it was read.
//! 5. **The ring never guesses.** If the kernel has lost a completion, or a
//!    panic has left a method half done, nobody knows what is in flight. The
//!    ring then submits nothing more, and its drop frees nothing that the kernel
//!    may touch.
//!
//! # The capsule
//!
//! Its `unsafe` operations are the calls that hand entries to the kernel, and
//! the commit of what the kernel has written into a lease.

use core::time::Duration;
use std::sync::Arc;

use memslab::{BufLease, SlabLease};
use rustix::{
  event::PollFlags,
  io::Errno,
  io_uring::{IoringCqeFlags, IoringEnterFlags, io_uring_sqe},
};

use crate::{
  config::ResolvedRing,
  entry,
  error::{DescriptorLimit, SetupError, Step, SubmitError, SystemRefused, TurnError},
  instance::Instance,
  kernel::Kernel,
  list::NONE,
  ops::{Key, OpTable, State, Work},
  queue::Completion,
  ring::{Limit, Wait},
  sockets::SocketTable,
};

/// How many cancels can be in the kernel at once. The rest wait for a later
/// turn.
pub(crate) const CANCELS: u32 = 64;

/// The slots that are not operations: the cancels, and the ring's own poll.
pub(crate) const RESERVED: u32 = CANCELS + 1;

/// How long a drop waits for the operations that it has cancelled.
const PATIENCE: Duration = Duration::from_secs(1);

/// How many nanoseconds one call of a drop waits at the most. Then it cancels
/// again, since a cancel can miss an operation that the kernel is about to try
/// once more.
const SLICE: u64 = 10_000_000;

/// Something that has happened.
#[derive(Debug)]
#[cfg_attr(
  not(any(test, memslab_uring_sim)),
  expect(dead_code, reason = "so far only the tests read what an operation did")
)]
pub(crate) enum Happened {
  /// An operation has done something, and goes on.
  Went { op: Key, token: u64, result: u32 },
  /// An operation is over. This is its last event.
  Ended {
    op: Key,
    token: u64,
    result: Result<u32, Errno>,
    lease: Option<SlabLease>,
  },
  /// A socket is closed. All of its operations had their last events before.
  Closed { token: u64 },
  /// Somebody has woken the ring.
  Woken,
}

/// The cancels in the kernel. Each has a slot, as an operation does.
#[derive(Debug)]
struct Cancels {
  /// One bit for each slot that has no entry in the kernel.
  free: u64,
  slots: [CancelSlot; CANCELS as usize],
}

#[derive(Clone, Copy, Debug)]
struct CancelSlot {
  generation: u32,
  /// The operation to cancel, or `None` for every one.
  target: Option<Key>,
}

impl Cancels {
  #[inline]
  const fn new() -> Self {
    Self {
      free: u64::MAX,
      slots: [CancelSlot {
        generation: 0,
        target: None,
      }; CANCELS as usize],
    }
  }

  #[inline]
  const fn has_room(&self) -> bool {
    self.free != 0
  }

  /// Takes a slot for a cancel of `target`.
  #[inline]
  fn take(&mut self, target: Option<Key>) -> Option<Key> {
    let index = self.free.trailing_zeros();
    // With no free slot this is 64, which is no slot.
    let slot = self.slots.get_mut(index as usize)?;
    slot.target = target;
    self.free &= self.free.wrapping_sub(1);
    Some(Key {
      index,
      generation: slot.generation,
    })
  }

  /// Gives back the slot of a cancel whose completion was read. Returns its
  /// target, or nothing if no such cancel was in the kernel.
  #[inline]
  fn give_back(&mut self, key: Key) -> Option<Option<Key>> {
    let slot = self.slots.get_mut(key.index as usize)?;
    let bit = 1_u64.wrapping_shl(key.index);
    if slot.generation != key.generation || self.free & bit != 0 {
      return None;
    }
    slot.generation = slot.generation.wrapping_add(1);
    self.free |= bit;
    Some(slot.target)
  }
}

/// What wakes the ring from another thread: a counter, and the ring's poll on
/// it.
#[derive(Debug)]
struct Bell<F> {
  counter: Arc<F>,
  generation: u32,
  /// Whether the poll has an entry in the kernel. If not, the next turn writes
  /// one.
  armed: bool,
}

/// The ring over the kernel `K`.
///
/// The fields are dropped in this order: the queues are unmapped and the ring is
/// closed before the sockets are, and before anything that the kernel may touch
/// is freed.
#[derive(Debug)]
pub(crate) struct Driver<K: Kernel> {
  instance: Instance<K>,
  sockets: SocketTable<K::Fd>,
  ops: OpTable,
  cancels: Cancels,
  bell: Bell<K::Fd>,
  kernel: K,
  /// How many slots of any kind have an entry in the kernel, or on the way
  /// there.
  in_kernel: u32,
  /// The completions that named no entry in the kernel.
  strays: u64,
  /// Whether a method is at work. It is still up in a drop only after a panic.
  busy: bool,
  /// Whether the kernel has lost a completion.
  lost: bool,
}

impl<K: Kernel> Driver<K> {
  /// A new ring on `kernel`, which belongs to the calling thread.
  pub(crate) fn new(kernel: K, sizes: &ResolvedRing) -> Result<Self, SetupError> {
    if let Some(allowed) = kernel.descriptor_limit()
      && allowed < u64::from(sizes.sockets())
    {
      let limit = DescriptorLimit::new(sizes.sockets(), allowed);
      return Err(SetupError::Descriptors(limit));
    }
    let mut ops = OpTable::new(sizes.ops()).map_err(SetupError::Memory)?;
    let sockets = SocketTable::new(sizes.sockets()).map_err(SetupError::Memory)?;
    let instance = Instance::new(kernel.clone(), sizes.sizes())?;
    let counter = kernel
      .counter()
      .map_err(|errno| SetupError::System(SystemRefused::new(Step::Waker, errno)))?;
    // From here on only the drop knows whether the kernel is done with it.
    ops.hold(true);
    Ok(Self {
      instance,
      sockets,
      ops,
      cancels: Cancels::new(),
      bell: Bell {
        counter: Arc::new(counter),
        generation: 0,
        armed: false,
      },
      kernel,
      in_kernel: 0,
      strays: 0,
      busy: false,
      lost: false,
    })
  }

  /// Runs a method that changes the ring. If it panics, `busy` stays up.
  #[inline]
  fn work<R>(&mut self, method: impl FnOnce(&mut Self) -> R) -> R {
    self.busy = true;
    let result = method(self);
    self.busy = false;
    result
  }

  /// The counter that wakes the ring.
  #[inline]
  pub(crate) fn counter(&self) -> &Arc<K::Fd> {
    &self.bell.counter
  }

  /// How many entries the kernel has.
  #[inline]
  pub(crate) fn in_kernel(&self) -> u32 {
    self.in_kernel
  }

  /// How many completions named no entry in the kernel.
  #[inline]
  pub(crate) fn strays(&self) -> u64 {
    self.strays
  }

  /// Gives a socket a place, or gives its descriptor back.
  #[inline]
  pub(crate) fn adopt(&mut self, fd: K::Fd) -> Result<Key, K::Fd> {
    self.work(|ring| ring.sockets.adopt(fd))
  }

  /// The descriptor of an open socket.
  #[inline]
  pub(crate) fn descriptor(&self, socket: Key) -> Option<&K::Fd> {
    self.sockets.descriptor(socket)
  }

  /// Asks for an operation, on `socket` unless it needs none. The next turn
  /// hands it to the kernel. A refusal gives the lease back.
  #[cfg_attr(
    not(any(test, memslab_uring_sim)),
    expect(dead_code, reason = "so far only the tests start operations")
  )]
  pub(crate) fn start(
    &mut self,
    work: Work,
    socket: Option<Key>,
    token: u64,
    lease: Option<SlabLease>,
  ) -> Result<Key, (SubmitError, Option<SlabLease>)> {
    self.work(|ring| {
      let (index, of_socket) = match socket {
        None => (NONE, None),
        Some(socket) => match ring.sockets.ops_of(socket) {
          Some(list) => (socket.index, Some(list)),
          None => return Err((SubmitError::UnknownSocket, lease)),
        },
      };
      ring
        .ops
        .start(work, index, of_socket, token, lease)
        .map_err(|lease| (SubmitError::Full, lease))
    })
  }

  /// Cancels an operation. Whether it was not over yet: its last event still
  /// comes.
  #[inline]
  pub(crate) fn cancel(&mut self, op: Key) -> bool {
    self.work(|ring| {
      let there = ring.ops.get(op).is_some();
      if there {
        ring.ops.mark(op.index);
      }
      there
    })
  }

  /// Closes a socket: ends its operations, and then closes its descriptor.
  /// Whether `socket` named an open one.
  #[inline]
  pub(crate) fn close(&mut self, socket: Key, token: u64) -> bool {
    self.work(|ring| match ring.sockets.close(socket, token) {
      Some(ops) => {
        ring.ops.mark_all_of(ops);
        ring.sockets.go_on_closing(socket.index);
        true
      }
      None => false,
    })
  }

  /// Hands the kernel what was asked for, waits, and collects what it has
  /// finished.
  #[inline]
  pub(crate) fn turn(&mut self, wait: Wait) -> Result<(), TurnError> {
    self.work(|ring| {
      ring.look_for_losses()?;
      while ring.write_entries() {
        ring.make_room()?;
      }
      let (mut at_least, mut within) = match wait.limit() {
        // A wait that is over at once lets one call collect more.
        Limit::Now if wait.count() > 0 => (wait.count(), Some(Duration::ZERO)),
        Limit::Now => (0, None),
        Limit::UpTo(limit) => (wait.count(), Some(limit)),
        Limit::Forever => (wait.count(), None),
      };
      if ring.has_events() {
        (at_least, within) = (0, None);
      }
      let unread = ring.instance.completions().waiting();
      let submissions = ring.instance.submissions();
      let nothing_to_do = submissions.waiting() == 0 && submissions.flags().is_empty();
      if nothing_to_do && (unread >= at_least || wait.limit() == Limit::Now) {
        return Ok(());
      }
      ring.call(at_least, within)
    })
  }

  /// Reads what has happened, one thing at a time.
  #[inline]
  pub(crate) fn next(&mut self) -> Option<Happened> {
    self.work(Self::read_next)
  }

  /// Cancels everything, and waits for it no longer than `within`. Returns how
  /// many entries the kernel still has.
  ///
  /// What happens meanwhile is dropped, and with it the memory and the sockets
  /// of the operations that end.
  pub(crate) fn finish(&mut self, within: Duration) -> u32 {
    self.work(|ring| ring.settle(within))
  }

  /// Whether something has happened that no completion will tell.
  #[inline]
  fn has_events(&self) -> bool {
    self.ops.next_ended().is_some() || self.sockets.has_closed()
  }

  /// Stops the ring if the kernel has lost a completion.
  #[inline]
  fn look_for_losses(&mut self) -> Result<(), TurnError> {
    if self.instance.completions().lost() != 0 {
      self.lost = true;
    }
    if self.lost {
      return Err(TurnError::Lost);
    }
    Ok(())
  }

  /// Writes an entry for everything that wants one. Whether the queue was too
  /// short for that.
  fn write_entries(&mut self) -> bool {
    if !self.bell.armed {
      let key = Key {
        index: self.ops.len().wrapping_add(CANCELS),
        generation: self.bell.generation,
      };
      let counter = self.kernel.number(&self.bell.counter);
      if !self.push(entry::poll(counter, PollFlags::IN, key.pack())) {
        return true;
      }
      self.bell.armed = true;
    }
    while let Some(index) = self.ops.next_to_cancel()
      && self.cancels.has_room()
    {
      if self.instance.submissions().room() == 0 {
        return true;
      }
      let Some(target) = self.ops.key(index) else {
        break;
      };
      self.push_cancel(Some(target));
      self.ops.cancel_sent(index);
    }
    while let Some(index) = self.ops.next_to_submit() {
      let Some(entry) = self.entry_of(index) else {
        // Not reached: every queued operation has an open socket and a lease
        // if it needs them. It ends as if it was cancelled.
        self.ops.mark(index);
        continue;
      };
      if !self.push(entry) {
        return true;
      }
      if let Some(op) = self.ops.at(index) {
        self.sockets.entry_written(op.socket());
      }
      self.ops.submitted(index);
    }
    false
  }

  /// Writes one entry. Whether there was room for it.
  #[inline]
  fn push(&mut self, entry: io_uring_sqe) -> bool {
    let written = self.instance.submissions().push(entry);
    if written {
      self.in_kernel = self.in_kernel.saturating_add(1);
    }
    written
  }

  /// Writes a cancel of `target`, or of everything, if there is a slot and room
  /// for it.
  #[inline]
  fn push_cancel(&mut self, target: Option<Key>) {
    if self.instance.submissions().room() == 0 {
      return;
    }
    let Some(slot) = self.cancels.take(target) else {
      return;
    };
    let key = Key {
      index: self.ops.len().wrapping_add(slot.index),
      generation: slot.generation,
    };
    self.push(match target {
      Some(target) => entry::cancel(target.pack(), key.pack()),
      None => entry::cancel_all(key.pack()),
    });
  }

  /// The entry of the operation at `index`.
  #[inline]
  fn entry_of(&mut self, index: u32) -> Option<io_uring_sqe> {
    let number = self.ops.key(index)?.pack();
    let op = self.ops.at_mut(index)?;
    let work = op.work();
    if work == Work::Nop {
      return Some(entry::nop(number));
    }
    let fd = self.sockets.descriptor_at(op.socket())?;
    let fd = self.kernel.number(fd);
    match work {
      Work::Nop => None,
      Work::Poll { events, .. } => Some(entry::poll(fd, events, number)),
      Work::Read => {
        let lease = op.lease_mut().filter(|lease| lease.is_empty())?;
        let len = u32::try_from(lease.capacity()).ok()?;
        Some(entry::receive(fd, lease.as_mut_ptr(), len, number))
      }
    }
  }

  /// Submits a full queue, so that more entries can be written.
  fn make_room(&mut self) -> Result<(), TurnError> {
    let offered = self.instance.submissions().waiting();
    // SAFETY: as in `call`.
    let answer = unsafe {
      self
        .instance
        .enter(offered, 0, IoringEnterFlags::empty(), None)
    };
    self.look_for_losses()?;
    match answer {
      Ok(0) => Err(TurnError::Refused(Errno::AGAIN)),
      Ok(_) => Ok(()),
      Err(errno) => Err(self.refused(errno)),
    }
  }

  /// Submits every entry that was written, and waits.
  fn call(&mut self, at_least: u32, within: Option<Duration>) -> Result<(), TurnError> {
    loop {
      let offered = self.instance.submissions().waiting();
      // SAFETY: an entry names a descriptor, or memory that lies in its
      // operation's slot. The slot keeps the memory until the entry's last
      // completion was read (rule 1), the ring has no reference to it (rule 2),
      // and the table leaks it rather than free it if that completion does not
      // come (rule 5).
      let answer = unsafe {
        self
          .instance
          .enter(offered, at_least, IoringEnterFlags::GETEVENTS, within)
      };
      self.look_for_losses()?;
      match answer {
        // The kernel had to stop on the way, and has not waited. It goes on
        // where it stopped.
        Ok(taken) if taken > 0 && taken < offered => {}
        Ok(0) if offered > 0 => return Err(TurnError::Refused(Errno::AGAIN)),
        // The time is up, or a signal came. The caller's loop goes on.
        Ok(_) | Err(Errno::TIME | Errno::INTR) => return Ok(()),
        Err(errno) => {
          if errno == Errno::AGAIN && offered > 0 {
            // No memory for a request. What is finished gives some back, and
            // the kernel does not get to it in a call that submits in vain.
            // SAFETY: as above.
            let _ = unsafe { self.instance.enter(0, 0, IoringEnterFlags::GETEVENTS, None) };
          }
          return Err(self.refused(errno));
        }
      }
    }
  }

  /// Waits for one completion, and submits nothing.
  fn wait_alone(&mut self, within: Duration) -> Result<(), TurnError> {
    // SAFETY: the argument in `call` holds for every entry that was written. This
    // call offers none of them.
    let answer = unsafe {
      self
        .instance
        .enter(0, 1, IoringEnterFlags::GETEVENTS, Some(within))
    };
    self.look_for_losses()?;
    match answer {
      Ok(_) | Err(Errno::TIME | Errno::INTR) => Ok(()),
      Err(errno) => Err(self.refused(errno)),
    }
  }

  /// What a refused call means for the ring.
  fn refused(&mut self, errno: Errno) -> TurnError {
    if errno == Errno::BADR {
      self.lost = true;
      return TurnError::Lost;
    }
    TurnError::Refused(errno)
  }

  fn read_next(&mut self) -> Option<Happened> {
    loop {
      if let Some(index) = self.ops.next_ended() {
        return self.end(index, Err(Errno::CANCELED));
      }
      if let Some(token) = self.sockets.next_closed() {
        return Some(Happened::Closed { token });
      }
      let completion = self.instance.completions().pop()?;
      if let Some(happened) = self.digest(completion) {
        return Some(happened);
      }
    }
  }

  /// Finds out what a completion means.
  #[inline]
  fn digest(&mut self, completion: Completion) -> Option<Happened> {
    let key = Key::unpack(completion.user_data());
    let last = !completion.flags().contains(IoringCqeFlags::MORE);
    let result = completion.outcome();
    if key.index < self.ops.len() {
      return self.digest_op(key, result, last);
    }
    let slot = Key {
      index: key.index.wrapping_sub(self.ops.len()),
      generation: key.generation,
    };
    if slot.index == CANCELS && self.bell.armed && slot.generation == self.bell.generation && last {
      return self.digest_bell(result);
    }
    match self.cancels.give_back(slot) {
      Some(target) => {
        self.in_kernel = self.in_kernel.saturating_sub(1);
        if let (Some(target), Err(_)) = (target, result) {
          self.ops.cancel_missed(target);
        }
        // CANARY: the slot is free while the operation's own completion is still
        // to come.
        #[cfg(memslab_uring_canary_slot)]
        if let Some(target) = target.filter(|&target| self.ops.get(target).is_some()) {
          return self.end(target.index, Err(Errno::CANCELED));
        }
      }
      None => self.strays = self.strays.saturating_add(1),
    }
    None
  }

  /// Finds out what the completion of an operation means.
  #[inline]
  fn digest_op(&mut self, key: Key, result: Result<u32, Errno>, last: bool) -> Option<Happened> {
    let op = self.ops.get(key).filter(|op| op.state() == State::InKernel);
    let Some(op) = op else {
      self.strays = self.strays.saturating_add(1);
      return None;
    };
    if !last {
      // The entry is still in the kernel.
      return None;
    }
    let (socket, token) = (op.socket(), op.token());
    // CANARY: the mark is ignored.
    let may_go_on = !op.marked() || cfg!(memslab_uring_canary_go_on);
    let goes_on = may_go_on && matches!(op.work(), Work::Poll { standing: true, .. });
    self.in_kernel = self.in_kernel.saturating_sub(1);
    self.sockets.entry_over(socket);
    if let (true, Ok(result)) = (goes_on, result) {
      self.ops.go_on(key.index);
      return Some(Happened::Went {
        op: key,
        token,
        result,
      });
    }
    self.end(key.index, result)
  }

  /// Somebody has woken the ring.
  #[inline]
  fn digest_bell(&mut self, result: Result<u32, Errno>) -> Option<Happened> {
    self.bell.armed = false;
    self.bell.generation = self.bell.generation.wrapping_add(1);
    self.in_kernel = self.in_kernel.saturating_sub(1);
    result.ok()?;
    // The counter goes back to zero before the caller looks at what it was woken
    // for. A wake that comes later makes the next poll complete at once.
    let _ = self.kernel.take(&self.bell.counter);
    Some(Happened::Woken)
  }

  /// Frees the slot of an operation that is over, and goes on with the close of
  /// its socket.
  #[inline]
  fn end(&mut self, index: u32, result: Result<u32, Errno>) -> Option<Happened> {
    let op = self.ops.key(index)?;
    let socket = self.ops.at(index)?.socket();
    let over = self.ops.end(index, self.sockets.ops_at(socket))?;
    self.sockets.go_on_closing(socket);
    let mut lease = over.lease;
    if let (Work::Read, Some(lease), Ok(len)) = (over.work, &mut lease, result) {
      // SAFETY: the lease was empty when its entry was written, so its spare
      // room starts where the kernel has written. The kernel reports how many
      // bytes that were. A length beyond the lease is refused.
      let _ = unsafe { BufLease::commit(lease, len as usize) };
    }
    Some(Happened::Ended {
      op,
      token: over.token,
      result,
      lease,
    })
  }

  /// Cancels everything, and waits for it. Returns how many entries the kernel
  /// still has.
  fn settle(&mut self, within: Duration) -> u32 {
    for index in 0..self.ops.len() {
      self.ops.mark(index);
    }
    let within = u64::try_from(within.as_nanos()).unwrap_or(u64::MAX);
    let end = self.kernel.now().saturating_add(within);
    loop {
      while self.read_next().is_some() {}
      let left = end.saturating_sub(self.kernel.now());
      if self.in_kernel == 0 || self.lost || left == 0 {
        return self.in_kernel;
      }
      self.push_cancel(None);
      let slice = Duration::from_nanos(left.min(SLICE));
      let answer = match self.call(self.in_kernel, Some(slice)) {
        // There was no memory for a request. What ends meanwhile gives some
        // back, and the next round offers the same entries again.
        Err(TurnError::Refused(Errno::AGAIN)) => self.wait_alone(slice),
        answer => answer,
      };
      if answer.is_err() {
        return self.in_kernel;
      }
    }
  }
}

impl<K: Kernel> Drop for Driver<K> {
  fn drop(&mut self) {
    // After a panic nobody knows what is in flight.
    let over = !self.busy && self.finish(PATIENCE) == 0 && !self.lost;
    // CANARY: everything is freed, whatever the kernel still uses.
    if over || cfg!(memslab_uring_canary_drop) {
      self.ops.hold(false);
    }
  }
}

#[cfg(any(test, memslab_uring_sim))]
pub(crate) mod model;

#[cfg(test)]
mod tests;
