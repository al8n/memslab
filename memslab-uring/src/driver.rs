//! The ring itself, over any kernel.
//!
//! # Who may touch what
//!
//! The kernel works on memory while our code does something else. These rules
//! keep the two apart:
//!
//! 1. **The ring owns what the kernel may touch:** the buffers that are lent, and
//!    whatever an entry names. It moves into one of the ring's tables before the
//!    kernel can see it, and out again after a completion has said that the
//!    kernel is done with it. Nobody has another way to it meanwhile.
//! 2. **The ring has no reference to it.** All of it lies on the heap or in a
//!    mapping, and none of it in the ring's own fields, so no `&mut` covers it.
//! 3. **Entries are written in `turn` alone,** from the operation table. So an
//!    operation that was cancelled before leaves none behind.
//! 4. **The completion queue has a place for everything.** Each slot has at most
//!    one entry in the kernel, so there is at most one last completion for each
//!    slot, and every other completion carries a buffer that is lent again only
//!    after it was read.
//! 5. **The ring never guesses.** If the kernel has lost a completion, or says what
//!    cannot be, or if a panic has left a method half done, nobody knows what the
//!    kernel still uses. The ring then submits and lends nothing more, and its drop
//!    frees nothing that the kernel may touch. After a loss the completions that are
//!    left are sound, and are read. In the other two cases nobody knows what one
//!    means, so none is read any more.
//!
//! # Receiving
//!
//! The entry of a receive on a TCP socket goes on until the connection ends. The
//! kernel can end it before, and then the ring writes another one:
//!
//! - at once, if the kernel had no room to say that there is more. Its last
//!   completion then brings bytes;
//! - at once, if the kernel had a reason of its own. After eight such ends in a
//!   row, without a byte between them, the receive fails;
//! - when there is a buffer again, if there was none left. Until then the receive
//!   waits here, behind those that came before it.
//!
//! **On any other socket an entry receives once,** and the ring writes the next one
//! at once. From Linux 6.17 on a Unix socket says that it is empty, also when its
//! peer has closed it behind the last bytes. An entry that goes on believes that,
//! waits for more, and is never told of the end. A new entry finds the end. TCP
//! says in the same place that there is more, if the end is its peer's. If the ring
//! has set it, with a [`shutdown`](Driver::shutdown), TCP says that it is empty too.
//! So from then on its entries receive once as well.
//!
//! **A turn does not wait beside a free buffer.** A turn lets as many receives go
//! on as the kernel can have buffers, because one of them alone can use up all.
//! But they can also be idle, and use none. If the turn then waited, a receive
//! that still waits here would not get its bytes, though there is a buffer for
//! them. So such a turn comes back at once, and the next one lets more go on.
//!
//! **A doubtful buffer is not a free one.** An error has named it, and the kernel
//! may have used it up. If it counted, a turn could let a receive go on that ends
//! at once for want of a buffer, and come back at once, again and again.
//!
//! # Sending
//!
//! A socket can take fewer bytes than an entry offers. The ring then writes
//! another entry for the rest, until all is sent. It does so too if the kernel ends
//! an entry for a reason of its own, but not more than eight times in a row
//! without a byte.
//!
//! # The capsule
//!
//! Its `unsafe` operations are the calls that hand entries and buffers to the
//! kernel, those that use an operation's field while no entry names it, and those
//! that believe a completion: that a buffer was written, that a field was, and that
//! a number is a new descriptor.

use core::{mem, net::SocketAddr, time::Duration};
use std::{net::Shutdown, os::fd::RawFd, sync::Arc};

use memslab::{LocalSlabPool, SlabLease};
use rustix::{
  event::PollFlags,
  io::Errno,
  io_uring::{IoringEnterFlags, io_uring_sqe},
};

use crate::{
  addresses::Addresses,
  config::ResolvedRing,
  entry,
  error::{
    DescriptorLimit, OsError, SetupError, ShutdownError, Step, SubmitError, SystemRefused,
    TurnError,
  },
  groups::Groups,
  instance::Instance,
  kernel::Kernel,
  ops::{Key, Op, OpTable, Over, Work},
  queue::Completion,
  ring::{RecvEnd, Wait},
  sends::{Progress, Sends, TxBuf},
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

/// How often in a row the kernel may end a receive or a send for reasons of its
/// own, without a byte between them, before that counts as failed.
const FAILURES: u8 = 8;

/// What the kernel answers when it has no memory for a request.
const NO_MEMORY: OsError = OsError::new(Errno::AGAIN);

/// Something that has happened.
#[derive(Debug)]
pub(crate) enum Happened {
  /// An accept is over: a connection, and who has made it, if that has an
  /// address of its own.
  Accepted {
    token: u64,
    result: Result<(Key, Option<SocketAddr>), Errno>,
  },
  /// A receive has brought bytes.
  Received { token: u64, lease: SlabLease },
  /// A receive is over. This is its last event.
  RecvEnded { token: u64, why: RecvEnd },
  /// A connect is over.
  Connected {
    token: u64,
    result: Result<(), Errno>,
  },
  /// A send is over. So many of its bytes were sent, and that is all, unless it has
  /// failed. A received buffer was already recycled, so `bytes` is `None`.
  Sent {
    token: u64,
    sent: usize,
    failed: Option<Errno>,
    bytes: Option<TxBuf>,
  },
  /// A socket is closed. All of its operations had their last events before.
  Closed { token: u64 },
  /// Somebody has woken the ring.
  Woken,
  /// A trial has done something, and goes on.
  #[cfg(any(test, memslab_uring_sim))]
  Went { op: Key, token: u64, result: u32 },
  /// A trial is over. This is its last event.
  #[cfg(any(test, memslab_uring_sim))]
  Ended {
    op: Key,
    token: u64,
    result: Result<u32, Errno>,
    lease: Option<SlabLease>,
  },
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
  /// The number of its entry, or of the next one.
  key: Key,
  /// The number of the entry to cancel, or `None` for every one.
  target: Option<Key>,
}

impl Cancels {
  /// The slots from the index `first` on.
  fn new(first: u32) -> Self {
    Self {
      free: u64::MAX,
      slots: core::array::from_fn(|index| CancelSlot {
        key: Key::first(first.wrapping_add(index as u32)),
        target: None,
      }),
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
    Some(slot.key)
  }

  /// Gives back the slot at `index` of a cancel whose completion was read.
  /// Returns its target, or nothing if no such cancel was in the kernel.
  #[inline]
  fn give_back(&mut self, index: u32, key: Key) -> Option<Option<Key>> {
    let slot = self.slots.get_mut(index as usize)?;
    let bit = 1_u64.wrapping_shl(index);
    if slot.key != key || self.free & bit != 0 {
      return None;
    }
    slot.key = key.next();
    self.free |= bit;
    Some(slot.target)
  }
}

/// What wakes the ring from another thread: a counter, and the ring's poll on
/// it.
#[derive(Debug)]
struct Bell<F> {
  counter: Arc<F>,
  key: Key,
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
  addresses: Addresses,
  sends: Sends,
  groups: Groups,
  cancels: Cancels,
  bell: Bell<K::Fd>,
  kernel: K,
  /// Where the receive buffers come from.
  pool: LocalSlabPool,
  /// How many slots of any kind have an entry in the kernel, or on the way
  /// there.
  in_kernel: u32,
  /// The owning ring's number, used to recycle `TxBuf::Received` buffers from
  /// this ring directly inside `end_send`.
  ring_number: Option<u32>,
  /// The completions that named no entry in the kernel.
  strays: u64,
  /// Whether a method is at work. After a panic it stays up for good.
  busy: bool,
  /// Whether the kernel has lost a completion.
  lost: bool,
  /// Whether the kernel has contradicted the ring's tables, or a method was called
  /// after another one had panicked. No completion is believed after that.
  confused: bool,
}

impl<K: Kernel> Driver<K> {
  /// A new ring on `kernel`, which belongs to the calling thread. It receives
  /// into slots of `pool`, whose classes `sizes` were resolved for.
  pub(crate) fn new(
    kernel: K,
    sizes: &ResolvedRing,
    pool: &LocalSlabPool,
  ) -> Result<Self, SetupError> {
    if let Some(allowed) = kernel.descriptor_limit()
      && allowed < u64::from(sizes.sockets())
    {
      let limit = DescriptorLimit::new(sizes.sockets(), allowed);
      return Err(SetupError::Descriptors(limit));
    }
    let ops = OpTable::new(sizes.ops()).map_err(SetupError::Memory)?;
    let addresses = Addresses::new(sizes.ops()).map_err(SetupError::Memory)?;
    let sends = Sends::new(sizes.ops()).map_err(SetupError::Memory)?;
    let sockets = SocketTable::new(sizes.sockets()).map_err(SetupError::Memory)?;
    let page = kernel.page_size();
    let groups = Groups::new(pool, sizes.rx(), page).map_err(SetupError::Memory)?;
    let instance = Instance::new(kernel.clone(), sizes.sizes())?;
    for registration in groups.registrations() {
      // SAFETY: the memory belongs to the groups. They go after the instance, or
      // are leaked if it goes with something in flight.
      unsafe { instance.register_buffers(registration) }?;
    }
    let counter = kernel
      .counter()
      .map_err(|errno| SetupError::System(SystemRefused::new(Step::Waker, errno)))?;
    let mut ring = Self {
      instance,
      sockets,
      cancels: Cancels::new(ops.len()),
      bell: Bell {
        counter: Arc::new(counter),
        key: Key::first(ops.len().wrapping_add(CANCELS)),
        armed: false,
      },
      ops,
      addresses,
      sends,
      groups,
      kernel,
      pool: pool.clone(),
      in_kernel: 0,
      ring_number: None,
      strays: 0,
      busy: false,
      lost: false,
      confused: false,
    };
    // From here on only the drop knows whether the kernel is done with it.
    ring.hold(true);
    Ok(ring)
  }

  /// Records the owning [`Ring`](crate::Ring)'s number so `end_send` can recycle
  /// received buffers belonging to this ring without returning them through
  /// [`Happened::Sent`].
  #[inline]
  pub(crate) const fn set_ring_number(&mut self, number: u32) {
    self.ring_number = Some(number);
  }

  /// Says whether the kernel may use what the ring's tables hold. If it may, a
  /// drop leaks them.
  fn hold(&mut self, held: bool) {
    self.ops.hold(held);
    self.addresses.hold(held);
    self.sends.hold(held);
    self.groups.hold(held);
  }

  /// Runs a method that changes the ring.
  ///
  /// If it panics, `busy` stays up. The next method, should somebody call one,
  /// finds that, leaves it up, and stops the ring.
  #[inline]
  fn work<R>(&mut self, method: impl FnOnce(&mut Self) -> R) -> R {
    let before = mem::replace(&mut self.busy, true);
    self.confused |= before;
    let result = method(self);
    self.busy = before;
    result
  }

  /// Whether the ring knows what the kernel has. If not, it has stopped for good.
  #[inline]
  const fn knows(&self) -> bool {
    !self.lost && !self.confused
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

  /// How many receives wait for a buffer.
  #[inline]
  pub(crate) fn waiting(&self) -> u32 {
    self.ops.waiting()
  }

  /// How many buffers the kernel can have, and how many are doubtful.
  #[inline]
  pub(crate) fn buffers(&self) -> (u32, u32) {
    self.groups.counts()
  }

  /// Gives a socket a place, or gives its descriptor back.
  #[inline]
  pub(crate) fn adopt(&mut self, fd: K::Fd) -> Result<Key, K::Fd> {
    self.work(|ring| {
      let tcp = ring.kernel.is_tcp(&fd);
      ring.sockets.adopt(fd, tcp)
    })
  }

  /// The descriptor of an open socket.
  #[inline]
  pub(crate) fn descriptor(&self, socket: Key) -> Option<&K::Fd> {
    self.sockets.descriptor(socket)
  }

  /// Receives from `socket` into buffers of `group`, until the connection ends
  /// or the receive is cancelled.
  #[inline]
  pub(crate) fn recv(&mut self, socket: Key, group: u8, token: u64) -> Result<Key, SubmitError> {
    self.work(|ring| {
      if group >= ring.groups.len() {
        return Err(SubmitError::UnknownClass);
      }
      if ring.sockets.receives(socket) == Some(true) {
        return Err(SubmitError::RecvInFlight);
      }
      let of_socket = ring.sockets.ops_of(socket);
      let of_socket = of_socket.ok_or(SubmitError::UnknownSocket)?;
      let op = ring
        .ops
        .start(Work::Recv { group }, socket.index(), Some(of_socket), token)
        .ok_or(SubmitError::Full)?;
      ring.sockets.set_receives(socket.index(), true);
      // A new receive does not overtake those that wait for a buffer.
      if ring.ops.first_waiting(group).is_some() {
        ring.ops.wait(op.index());
      }
      Ok(op)
    })
  }

  /// Accepts one connection from `listener`. A place for it is kept from now on.
  #[inline]
  pub(crate) fn accept(&mut self, listener: Key, token: u64) -> Result<Key, SubmitError> {
    self.work(|ring| {
      if ring.sockets.descriptor(listener).is_none() {
        return Err(SubmitError::UnknownSocket);
      }
      let place = ring.sockets.reserve().ok_or(SubmitError::Full)?;
      let of_socket = ring.sockets.ops_of(listener);
      let work = Work::Accept { place };
      let op = ring.ops.start(work, listener.index(), of_socket, token);
      if op.is_none() {
        ring.sockets.give_up(place);
      }
      op.ok_or(SubmitError::Full)
    })
  }

  /// Connects `socket` to a peer.
  #[inline]
  pub(crate) fn connect(
    &mut self,
    socket: Key,
    to: SocketAddr,
    token: u64,
  ) -> Result<Key, SubmitError> {
    self.work(|ring| {
      let of_socket = ring.sockets.ops_of(socket);
      let of_socket = of_socket.ok_or(SubmitError::UnknownSocket)?;
      let op = ring
        .ops
        .start(Work::Connect, socket.index(), Some(of_socket), token)
        .ok_or(SubmitError::Full)?;
      // SAFETY: only entries of this slot name the field. The slot was free, so it
      // has none in the kernel.
      unsafe { ring.addresses.write(op.index(), to) };
      Ok(op)
    })
  }

  /// Sends all of `bytes` on `socket`. A refusal gives them back.
  #[inline]
  pub(crate) fn send(
    &mut self,
    socket: Key,
    bytes: TxBuf,
    token: u64,
  ) -> Result<Key, (SubmitError, TxBuf)> {
    self.work(|ring| {
      if ring.sockets.sends(socket) == Some(true) {
        return Err((SubmitError::SendInFlight, bytes));
      }
      let Some(of_socket) = ring.sockets.ops_of(socket) else {
        return Err((SubmitError::UnknownSocket, bytes));
      };
      let op = ring
        .ops
        .start(Work::Send, socket.index(), Some(of_socket), token);
      let Some(op) = op else {
        return Err((SubmitError::Full, bytes));
      };
      ring.sockets.set_sends(socket.index(), true);
      ring.sends.keep(op.index(), bytes);
      Ok(op)
    })
  }

  /// Ends one direction of a socket's connection, or both, at once. The socket's
  /// receive is cancelled with the direction in which it receives. Its entry might
  /// never be told of an end that this side has set. The entry of another one is.
  #[inline]
  pub(crate) fn shutdown(&mut self, socket: Key, how: Shutdown) -> Result<(), ShutdownError> {
    self.work(|ring| {
      let fd = ring.sockets.descriptor(socket);
      let fd = fd.ok_or(ShutdownError::UnknownSocket)?;
      let answer = ring.kernel.shutdown(fd, how);
      answer.map_err(|errno| ShutdownError::Refused(OsError::new(errno)))?;
      if how != Shutdown::Write
        && let Some(ops) = ring.sockets.ops_of(socket)
      {
        ring.ops.mark_receive_of(*ops);
        ring.sockets.shut(socket.index());
      }
      Ok(())
    })
  }

  /// Gives the kernel a buffer again that it has filled. If it has enough, or if
  /// the pool wipes every slot that comes back, the pool gets the buffer.
  #[inline]
  pub(crate) fn recycle(&mut self, lease: SlabLease) {
    self.work(|ring| ring.recycle_inner(lease));
  }

  #[inline]
  fn recycle_inner(&mut self, lease: SlabLease) {
    if self.knows() && !self.pool.zeroize_on_return() {
      self.groups.lend_again(lease);
    }
  }

  /// Cancels an operation. Whether it was not over yet: its last event still
  /// comes.
  #[inline]
  pub(crate) fn cancel(&mut self, op: Key) -> bool {
    self.work(|ring| {
      let there = ring.ops.get(op).is_some();
      if there {
        ring.ops.mark(op.index());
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
        ring.sockets.go_on_closing(socket.index());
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
      let behind = ring.lend_buffers();
      while ring.write_entries() {
        ring.make_room()?;
      }
      let (mut at_least, mut within) = (wait.count(), wait.within());
      if behind || ring.has_events() {
        (at_least, within) = (0, None);
      }
      let unread = ring.instance.completions().waiting();
      let submissions = ring.instance.submissions();
      let nothing_to_do = submissions.waiting() == 0 && submissions.flags().is_empty();
      if nothing_to_do && (unread >= at_least || within == Some(Duration::ZERO)) {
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
  /// many entries the kernel still has. If nobody knows, that is one at least.
  ///
  /// What happens meanwhile is dropped, and with it the memory and the sockets
  /// of the operations that end.
  pub(crate) fn finish(&mut self, within: Duration) -> u32 {
    self.work(|ring| {
      let left = ring.settle(within);
      if ring.knows() { left } else { left.max(1) }
    })
  }

  /// Whether something has happened that no completion will tell.
  #[inline]
  fn has_events(&self) -> bool {
    self.ops.next_ended().is_some() || self.sockets.has_closed()
  }

  /// Lends the kernel every free slot of the pool that it has room for. Then lets
  /// receives that wait for a buffer go on, as many as the kernel can have
  /// buffers.
  ///
  /// Whether there is still one that waits, though the kernel can have a buffer
  /// for it.
  #[inline]
  fn lend_buffers(&mut self) -> bool {
    let mut behind = false;
    for group in 0..self.groups.len() {
      self.groups.fill(group, &self.pool);
      let lent = self.groups.lent(group);
      self.ops.wake(group, lent);
      behind |= lent > 0 && self.ops.first_waiting(group).is_some();
    }
    behind
  }

  /// Stops the ring if the kernel has lost a completion, and says so if it was
  /// stopped before.
  #[inline]
  fn look_for_losses(&mut self) -> Result<(), TurnError> {
    if self.instance.completions().lost() != 0 {
      self.lost = true;
    }
    if self.knows() {
      Ok(())
    } else {
      Err(TurnError::Lost)
    }
  }

  /// Writes an entry for everything that wants one. Whether the queue was too
  /// short for that.
  fn write_entries(&mut self) -> bool {
    if !self.bell.armed {
      let counter = self.kernel.number(&self.bell.counter);
      let number = self.bell.key.pack();
      if !self.push(entry::poll(counter, PollFlags::IN, number)) {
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
      let Some(target) = self.ops.at(index).map(Op::entry) else {
        break;
      };
      self.push_cancel(Some(target));
      self.ops.cancel_sent(index);
    }
    while let Some(index) = self.ops.next_to_submit() {
      let Some(entry) = self.entry_of(index) else {
        // Not reached: every queued operation has a descriptor. This one ends as
        // if it was cancelled.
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
    let Some(key) = self.cancels.take(target) else {
      return;
    };
    self.push(match target {
      Some(target) => entry::cancel(target.pack(), key.pack()),
      None => entry::cancel_all(key.pack()),
    });
  }

  /// The entry of the operation at `index`.
  #[inline]
  fn entry_of(&mut self, index: u32) -> Option<io_uring_sqe> {
    let op = self.ops.at(index)?;
    let number = op.entry().pack();
    let fd = self.sockets.descriptor_at(op.socket());
    let fd = fd.map(|fd| self.kernel.number(fd));
    match op.work() {
      Work::Recv { group } => {
        // CANARY: every entry goes on.
        let goes_on = self.sockets.goes_on(op.socket()) || cfg!(memslab_uring_canary_end);
        Some(entry::receive(fd?, u16::from(group), goes_on, number))
      }
      Work::Accept { .. } => {
        // SAFETY: only entries of this slot name the field, and the slot has none
        // in the kernel.
        let (address, len) = unsafe { self.addresses.ready(index) }?;
        Some(entry::accept(fd?, address, len, number))
      }
      Work::Connect => {
        // SAFETY: as above.
        let (address, len) = unsafe { self.addresses.written(index) }?;
        Some(entry::connect(fd?, address, len, number))
      }
      Work::Send => {
        let (from, len) = self.sends.rest(index)?;
        Some(entry::send(fd?, from, len, number))
      }
      #[cfg(any(test, memslab_uring_sim))]
      _ => self.entry_of_trial(index, fd, number),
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
      Ok(0) => Err(TurnError::Refused(NO_MEMORY)),
      Ok(_) => Ok(()),
      Err(errno) => Err(self.refused(errno)),
    }
  }

  /// Submits every entry that was written, and waits.
  fn call(&mut self, at_least: u32, within: Option<Duration>) -> Result<(), TurnError> {
    loop {
      let offered = self.instance.submissions().waiting();
      // SAFETY: an entry names a descriptor, a group of buffers, or the field or
      // the bytes of its operation's slot. The ring's tables keep the memory until
      // the entry's last completion was read (rule 1), the ring has no reference to
      // it (rule 2), and the tables leak it rather than free it if that completion
      // does not come (rule 5).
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
        Ok(0) if offered > 0 => return Err(TurnError::Refused(NO_MEMORY)),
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
    TurnError::Refused(OsError::new(errno))
  }

  fn read_next(&mut self) -> Option<Happened> {
    loop {
      if let Some(index) = self.ops.next_ended() {
        return self.end(index);
      }
      if let Some(token) = self.sockets.next_closed() {
        return Some(Happened::Closed { token });
      }
      if self.confused {
        return None;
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
    let number = Key::unpack(completion.user_data());
    if number.index() < self.ops.len() {
      return self.digest_op(number, completion);
    }
    let result = completion.outcome();
    if number == self.bell.key && self.bell.armed && completion.is_last() {
      return self.digest_bell(result);
    }
    let slot = number.index().wrapping_sub(self.ops.len());
    match self.cancels.give_back(slot, number) {
      Some(target) => {
        self.in_kernel = self.in_kernel.saturating_sub(1);
        if let (Some(target), Err(_)) = (target, result) {
          self.ops.cancel_missed(target);
        }
        // CANARY: the slot is free while the operation's own completion is still
        // to come.
        #[cfg(memslab_uring_canary_slot)]
        if let Some(target) = target.filter(|&target| self.ops.with_entry(target).is_some()) {
          return self.end(target.index());
        }
      }
      None => self.strays = self.strays.saturating_add(1),
    }
    None
  }

  /// Finds out what a completion of an operation means.
  #[inline]
  fn digest_op(&mut self, number: Key, completion: Completion) -> Option<Happened> {
    let Some(op) = self.ops.with_entry(number) else {
      self.strays = self.strays.saturating_add(1);
      return None;
    };
    let (index, socket) = (number.index(), op.socket());
    let (work, token) = (op.work(), op.token());
    // CANARY: the mark is ignored. But not while the cancel is still to be written:
    // the operation is in the list for that, and cannot be in another one.
    let ignored = cfg!(memslab_uring_canary_go_on) && op.cancel_is_sent();
    let marked = op.marked() && !ignored;
    if completion.is_last() {
      self.in_kernel = self.in_kernel.saturating_sub(1);
      self.sockets.entry_over(socket);
      self.ops.entry_over(index);
    }
    match work {
      Work::Recv { group } => self.digest_recv(index, group, token, marked, completion),
      // Every other entry has a single completion.
      _ if !completion.is_last() => None,
      Work::Accept { place } => self.end_accept(index, place, completion.outcome()),
      Work::Connect => self.end_connect(index, completion.outcome()),
      Work::Send => self.digest_send(index, marked, completion.outcome()),
      #[cfg(any(test, memslab_uring_sim))]
      _ => self.digest_trial(index, marked, completion.outcome()),
    }
  }

  /// Finds out what a completion of the receive at `index` means. It can bring
  /// bytes, or the end of the entry, or both at once.
  #[inline]
  fn digest_recv(
    &mut self,
    index: u32,
    group: u8,
    token: u64,
    marked: bool,
    completion: Completion,
  ) -> Option<Happened> {
    let outcome = completion.outcome();
    let lease = match (completion.buffer(), outcome) {
      (Some(number), Ok(len)) => {
        // SAFETY: the completion was read. It says that the kernel has written
        // `len` bytes to the start of the buffer, and is done with it.
        let lease = unsafe { self.groups.take(group, number, len) };
        if lease.is_none() {
          return self.contradiction();
        }
        lease
      }
      (Some(number), Err(_)) => {
        self.groups.doubt(group, number);
        None
      }
      // Bytes, and nobody knows where.
      (None, Ok(1..)) => return self.contradiction(),
      (None, _) => None,
    };
    // A worker thread of Linux 6.1 can hand a buffer over at the end of a stream,
    // with nothing in it. That one goes back to the pool.
    let lease = lease.filter(|lease| !lease.is_empty());
    if lease.is_some() {
      self.ops.has_moved(index);
    }
    if completion.is_last() {
      match (&lease, marked) {
        (None, _) => return self.stopped(index, group, marked, outcome),
        (Some(_), true) => self.ops.end_later(index),
        (Some(_), false) => self.receive_on(index, group),
      }
    }
    lease.map(|lease| Happened::Received { token, lease })
  }

  /// A completion says what cannot be. So the kernel has something else than the
  /// ring believes, and nobody knows what.
  #[cold]
  fn contradiction(&mut self) -> Option<Happened> {
    self.confused = true;
    None
  }

  /// The entry of the receive at `index` has ended, and has brought no bytes with
  /// its last completion. Either the receive goes on, or this is its end.
  fn stopped(
    &mut self,
    index: u32,
    group: u8,
    marked: bool,
    outcome: Result<u32, Errno>,
  ) -> Option<Happened> {
    let why = match outcome {
      Ok(_) => RecvEnd::Eof,
      Err(Errno::NOBUFS) if !marked => {
        self.ops.wait(index);
        return None;
      }
      // The kernel's own reasons, which say nothing about the connection.
      Err(errno @ (Errno::CANCELED | Errno::INTR | Errno::AGAIN | Errno::NOMEM)) if !marked => {
        if self.ops.failed(index) < FAILURES {
          self.receive_on(index, group);
          return None;
        }
        RecvEnd::Failed(OsError::new(errno))
      }
      Err(Errno::NOBUFS | Errno::CANCELED | Errno::INTR | Errno::AGAIN | Errno::NOMEM) => {
        RecvEnd::Cancelled
      }
      Err(errno) => RecvEnd::Failed(OsError::new(errno)),
    };
    self.end_recv(index, why)
  }

  /// Lets a receive go on with the next turn, or behind those that wait for a
  /// buffer already.
  #[inline]
  fn receive_on(&mut self, index: u32, group: u8) {
    if self.ops.first_waiting(group).is_some() {
      self.ops.wait(index);
    } else {
      self.ops.go_on(index);
    }
  }

  /// Finds out what the completion of the send at `index` means. The send goes on
  /// with the rest of its bytes, or is over.
  #[inline]
  fn digest_send(
    &mut self,
    index: u32,
    marked: bool,
    outcome: Result<u32, Errno>,
  ) -> Option<Happened> {
    let failed = match outcome {
      Ok(count) => match self.sends.took(index, count) {
        Progress::Done => None,
        Progress::More if count > 0 && !marked => {
          self.ops.has_moved(index);
          self.ops.go_on(index);
          return None;
        }
        Progress::More if count > 0 => Some(Errno::CANCELED),
        // It has taken no byte, though there were some, and names no error.
        Progress::More => Some(Errno::IO),
        Progress::Impossible => return self.contradiction(),
      },
      // The kernel's own reasons, which say nothing about the connection.
      Err(errno @ (Errno::CANCELED | Errno::INTR | Errno::AGAIN | Errno::NOMEM)) => {
        if marked {
          Some(Errno::CANCELED)
        } else if self.ops.failed(index) < FAILURES {
          self.ops.go_on(index);
          return None;
        } else {
          Some(errno)
        }
      }
      Err(errno) => Some(errno),
    };
    self.end_send(index, failed)
  }

  /// Somebody has woken the ring.
  #[inline]
  fn digest_bell(&mut self, result: Result<u32, Errno>) -> Option<Happened> {
    self.bell.armed = false;
    self.bell.key = self.bell.key.next();
    self.in_kernel = self.in_kernel.saturating_sub(1);
    result.ok()?;
    // The counter goes back to zero before the caller looks at what it was woken
    // for. A wake that comes later makes the next poll complete at once.
    let _ = self.kernel.take(&self.bell.counter);
    Some(Happened::Woken)
  }

  /// The last event of an operation that ends without a completion of its own: it
  /// was cancelled.
  #[inline]
  fn end(&mut self, index: u32) -> Option<Happened> {
    match self.ops.at(index)?.work() {
      Work::Recv { .. } => self.end_recv(index, RecvEnd::Cancelled),
      Work::Accept { place } => self.end_accept(index, place, Err(Errno::CANCELED)),
      Work::Connect => self.end_connect(index, Err(Errno::CANCELED)),
      Work::Send => self.end_send(index, Some(Errno::CANCELED)),
      #[cfg(any(test, memslab_uring_sim))]
      _ => self.end_trial(index, Err(Errno::CANCELED)),
    }
  }

  /// The last event of a receive.
  #[inline]
  fn end_recv(&mut self, index: u32, why: RecvEnd) -> Option<Happened> {
    self
      .sockets
      .set_receives(self.ops.at(index)?.socket(), false);
    let token = self.release(index)?.token;
    Some(Happened::RecvEnded { token, why })
  }

  /// The only event of an accept. If it has brought a connection, that gets the
  /// place that was kept for it.
  #[inline]
  fn end_accept(
    &mut self,
    index: u32,
    place: u32,
    outcome: Result<u32, Errno>,
  ) -> Option<Happened> {
    // A connection is of the same kind as its listener.
    let listener = self.ops.at(index).map(Op::socket);
    let tcp = listener.is_some_and(|listener| self.sockets.is_tcp(listener));
    let number = outcome.and_then(|number| RawFd::try_from(number).map_err(|_| Errno::BADF));
    let result = number.and_then(|number| {
      // SAFETY: the completion was just read, and has brought a new descriptor.
      // The kernel has told nobody else of it.
      let fd = unsafe { self.kernel.own(number) };
      // SAFETY: that was the entry's only completion, so the kernel is done with
      // the field.
      let peer = unsafe { self.addresses.read(index) };
      let socket = self.sockets.settle(place, fd, tcp);
      Ok((socket.map_err(|_| Errno::BADF)?, peer))
    });
    if result.is_err() {
      self.sockets.give_up(place);
    }
    let token = self.release(index)?.token;
    Some(Happened::Accepted { token, result })
  }

  /// The only event of a connect.
  #[inline]
  fn end_connect(&mut self, index: u32, outcome: Result<u32, Errno>) -> Option<Happened> {
    let token = self.release(index)?.token;
    Some(Happened::Connected {
      token,
      result: outcome.map(|_| ()),
    })
  }

  /// The only event of a send.
  #[inline]
  fn end_send(&mut self, index: u32, failed: Option<Errno>) -> Option<Happened> {
    let (bytes, sent) = self.sends.take(index)?;
    self.sockets.set_sends(self.ops.at(index)?.socket(), false);
    let token = self.release(index)?.token;
    let bytes = match bytes {
      TxBuf::Received(buf) if self.ring_number.is_some() => {
        if Some(buf.ring()) == self.ring_number {
          self.recycle_inner(buf.into_lease());
        }
        None
      }
      bytes => Some(bytes),
    };
    Some(Happened::Sent {
      token,
      sent,
      failed,
      bytes,
    })
  }

  /// Frees the slot of an operation that is over, and goes on with the close of
  /// its socket.
  #[inline]
  fn release(&mut self, index: u32) -> Option<Over> {
    let socket = self.ops.at(index)?.socket();
    let over = self.ops.end(index, self.sockets.ops_at(socket))?;
    self.sockets.go_on_closing(socket);
    Some(over)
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
      if self.in_kernel == 0 || !self.knows() || left == 0 {
        return self.in_kernel;
      }
      self.push_cancel(None);
      let slice = Duration::from_nanos(left.min(SLICE));
      let answer = match self.call(self.in_kernel, Some(slice)) {
        // There was no memory for a request. What ends meanwhile gives some
        // back, and the next round offers the same entries again.
        Err(TurnError::Refused(NO_MEMORY)) => self.wait_alone(slice),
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
    let over = !self.busy && self.finish(PATIENCE) == 0;
    // CANARY: everything is freed, whatever the kernel still uses.
    if over || cfg!(memslab_uring_canary_drop) {
      self.hold(false);
    }
  }
}

#[cfg(any(test, memslab_uring_sim))]
pub(crate) mod model;

#[cfg(any(test, memslab_uring_sim))]
mod trial;

#[cfg(test)]
mod tests;
