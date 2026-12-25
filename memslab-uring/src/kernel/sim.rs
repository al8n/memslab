//! A kernel in user space, for the tests.
//!
//! It keeps an instance in the same shared memory as the real kernel, and takes
//! and posts entries through raw pointers and atomics, as a second party would.
//! It refuses what the real kernel refuses, and it runs what the real one defers
//! inside the ring's own calls. What it does, and when, is held against the real
//! kernels by the scripts of `conformance`.
//!
//! # What it knows
//!
//! - Seven operations: `NOP`, `POLL_ADD`, `ASYNC_CANCEL`, `ACCEPT`, `CONNECT`,
//!   `RECV` and `SEND`. A `RECV` puts what it gets into memory that the entry
//!   names, or into the buffers of a group. Into those it can go on.
//! - Four kinds of file: a counter, as `eventfd(2)` makes, one end of a stream, of
//!   TCP or of a pair of Unix sockets, a listener, and a socket without a
//!   connection. A file lives while a descriptor or a request holds it, or while a
//!   listener has it for a later accept.
//! - A stream holds so many bytes that a ring has sent and the other end has not
//!   read. A test's own sends always fit.
//! - Time passes only while a call waits.
//!
//! A wait that nothing would ever end is a panic here, because a real one would
//! hang.
//!
//! # What it chooses
//!
//! By itself it does what the real kernel does when nothing is in its way. A
//! test can give it [choices](Sim::choose): then it takes entries in part,
//! finishes operations in another order, and posts what ends them in yet another,
//! lets a wait end early, tries an operation again when a cancel looks for it, ends
//! a receive or a send for a reason of its own, or takes fewer bytes than there is
//! room for.

use core::{
  alloc::Layout,
  cell::RefCell,
  ffi::c_void,
  net::{Ipv4Addr, SocketAddr},
  ptr::NonNull,
  sync::atomic::{AtomicU32, Ordering},
  time::Duration,
};
use std::{
  alloc::{alloc_zeroed, dealloc, handle_alloc_error},
  collections::{BTreeMap, VecDeque},
  net::Shutdown,
  os::fd::RawFd,
  rc::Rc,
  thread::{self, ThreadId},
};

use rustix::{
  event::PollFlags,
  io::Errno,
  io_uring::{
    IoringAsyncCancelFlags, IoringCqeFlags, IoringEnterFlags, IoringFeatureFlags, IoringOp,
    IoringRecvFlags, IoringRegisterOp, IoringSetupFlags, IoringSqFlags, IoringSqeFlags, SendFlags,
    SocketFlags, io_uring_buf_reg, io_uring_params, io_uring_sqe,
  },
  thread::CpuSet,
};

use super::{Area, Kernel};
use crate::queue::{Completion, Word};

use self::buffers::{Buffers, Lent};

#[cfg(test)]
pub(crate) mod apart;
pub(crate) mod buffers;

/// What tells one release of Linux from another, as far as a ring can see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Release {
  /// The queue of submissions needs no array of places: from 6.6 on.
  no_array: bool,
  /// One call runs at most so many deferred items, or as many as it waits for:
  /// from 6.13 on.
  batch: Option<u32>,
  /// One call runs the newest deferred item first, and whatever comes while it
  /// does: before 6.6. Then it runs the oldest first, and once it has done enough
  /// it leaves what has come meanwhile to the next call.
  newest_first: bool,
  /// A receive that goes on stops when its socket says that it is empty: from
  /// 6.6 on. Before, it always asks for another buffer first. So the one that
  /// takes the last buffer ends for want of the next, though it needs none.
  listens: bool,
  /// Unix sockets say whether they are empty: from 6.17 on. TCP always did.
  unix_speaks: bool,
  /// Completions behind which others come are collected first, so many of them,
  /// and posted then. So they are kept if they do not fit: before 6.10, and not
  /// in 6.1. Otherwise their entry ends with the first one that does not fit.
  stage: Option<usize>,
  /// A completion that ends an entry waits for the end of the call's work, and is
  /// posted behind the others: in 6.1 and 6.6. But 6.1 posts it at once if it has
  /// given the operation up, because that was cancelled or finds no buffer. So there
  /// "no buffer" can come before the completions that say who has got them.
  ends_last: bool,
}

impl Release {
  /// Linux 6.1, the oldest that the ring runs on.
  pub(crate) const V6_1: Self = Self {
    no_array: false,
    batch: None,
    newest_first: true,
    listens: false,
    unix_speaks: false,
    stage: None,
    ends_last: true,
  };
  /// Linux 6.6.
  pub(crate) const V6_6: Self = Self {
    no_array: true,
    batch: None,
    newest_first: false,
    listens: true,
    unix_speaks: false,
    stage: Some(16),
    ends_last: true,
  };
  /// Linux 6.12.
  pub(crate) const V6_12: Self = Self {
    stage: None,
    ends_last: false,
    ..Self::V6_6
  };
  /// Linux 6.18.
  pub(crate) const V6_18: Self = Self {
    no_array: true,
    batch: Some(20),
    newest_first: false,
    listens: true,
    unix_speaks: true,
    stage: None,
    ends_last: false,
  };
  /// Every release that differs from the others.
  pub(crate) const ALL: [Self; 4] = [Self::V6_1, Self::V6_6, Self::V6_12, Self::V6_18];

  /// The release that `major.minor` behaves as.
  pub(crate) fn of(major: u32, minor: u32) -> Self {
    let release = (major, minor);
    if release < (6, 6) {
      Self::V6_1
    } else if release < (6, 10) {
      Self::V6_6
    } else if release < (6, 13) {
      Self::V6_12
    } else {
      Self {
        unix_speaks: release >= (6, 17),
        ..Self::V6_18
      }
    }
  }
}

/// A system call that a test can count, and make fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Call {
  Setup,
  Map,
  Register,
  Enter,
  Affinity,
  Counter,
}

/// What the kernel does where it is free to choose: one byte for each choice.
/// Without a byte it chooses the first possibility, the ordinary one.
#[derive(Debug, Default)]
struct Choices(VecDeque<u8>);

impl Choices {
  /// One of `count` possibilities.
  fn of(&mut self, count: usize) -> usize {
    if count < 2 {
      return 0;
    }
    self
      .0
      .pop_front()
      .map_or(0, |byte| usize::from(byte) % count)
  }

  /// Whether something rare happens.
  fn rarely(&mut self) -> bool {
    self.of(8) == 1
  }
}

/// Something that happens outside the ring while it waits.
#[derive(Clone, Copy, Debug)]
enum Soon {
  /// Somebody adds one to the counter with this number.
  Signal(RawFd),
}

/// The simulated kernel. A clone is another handle to the same one.
#[derive(Clone, Debug)]
pub(crate) struct Sim(Rc<RefCell<World>>);

#[derive(Debug)]
struct World {
  release: Release,
  files: Files,
  instance: Option<Engine>,
  soon: VecDeque<Soon>,
  /// How often each call was made.
  calls: BTreeMap<Call, u32>,
  /// The calls to refuse: which one, counted from 1, and with what.
  refused: BTreeMap<(Call, u32), Errno>,
  /// Features that this kernel does not report, though its release has them.
  lacking: IoringFeatureFlags,
  /// Operations that this kernel does not have, though its release has them.
  without: Vec<IoringOp>,
  /// The last word on what a setup reports.
  twist: Option<fn(&mut io_uring_params)>,
  /// The nanoseconds that calls have waited.
  clock: u64,
  /// How many descriptors this process may have open.
  descriptors: Option<u64>,
  /// The requests of an instance that has gone, if they outlive it, and the
  /// buffers that they can take.
  orphans: Vec<Request>,
  orphaned: BTreeMap<u16, Buffers>,
  rules: Rules,
}

/// How this kernel differs from an obliging one, and what it is strict about.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Rules {
  /// Closing a descriptor that an entry names is a panic. The real kernel lets
  /// it happen, and the number then names something else.
  pub(crate) no_early_close: bool,
  /// No cancel finds a request, so it is over when its file is ready, or never.
  pub(crate) no_cancel: bool,
  /// The work that waits for the ring's call goes on waiting, as if there were
  /// always enough other work in front of it.
  pub(crate) no_deferred_work: bool,
  /// A completion that does not fit is lost, as if there were no memory to keep
  /// it in.
  pub(crate) no_memory: bool,
  /// There is never room for a completion behind which others of its entry are
  /// to come, as if the queue were full.
  pub(crate) no_room_for_more: bool,
  /// The next call to enter the ring is a panic.
  pub(crate) panic: bool,
}

impl Sim {
  pub(crate) fn new(release: Release) -> Self {
    Self(Rc::new(RefCell::new(World {
      release,
      files: Files::default(),
      instance: None,
      soon: VecDeque::new(),
      calls: BTreeMap::new(),
      refused: BTreeMap::new(),
      lacking: IoringFeatureFlags::empty(),
      without: Vec::new(),
      twist: None,
      clock: 0,
      descriptors: None,
      orphans: Vec::new(),
      orphaned: BTreeMap::new(),
      rules: Rules::default(),
    })))
  }

  /// Changes the rules.
  pub(crate) fn rule(&self, change: impl FnOnce(&mut Rules)) {
    change(&mut self.0.borrow_mut().rules);
  }

  /// Gives the kernel its next choices.
  pub(crate) fn choose(&self, choices: impl IntoIterator<Item = u8>) {
    let mut world = self.0.borrow_mut();
    let instance = world.instance.as_mut().expect("an instance that chooses");
    instance.choices.0.extend(choices);
  }

  /// Allows this process so many descriptors.
  pub(crate) fn allow_descriptors(&self, count: u64) {
    self.0.borrow_mut().descriptors = Some(count);
  }

  /// How many entries the kernel has taken so far.
  pub(crate) fn taken(&self) -> u64 {
    self.0.borrow().instance.as_ref().map_or(0, |it| it.taken)
  }

  /// The numbers of everything that the kernel has: of the entries that it has
  /// not taken, of the requests in flight, and of the completions that did not
  /// fit. The completions in the queue are not among them.
  pub(crate) fn numbers(&self) -> Vec<u64> {
    let world = self.0.borrow();
    let instance = world.instance.as_ref().expect("an instance");
    let queued = instance.queued().into_iter().map(|(number, _)| number);
    let in_flight = instance.requests.values().map(|request| request.user_data);
    let kept = instance.kept.iter().map(Completion::user_data);
    queued.chain(in_flight).chain(kept).collect()
  }

  /// Posts a completion that belongs to no request.
  pub(crate) fn forge(&self, completion: Completion) {
    let mut world = self.0.borrow_mut();
    let instance = world.instance.as_mut().expect("an instance");
    instance.write(completion);
  }

  /// Lets the requests of an instance that has gone do their last work: they
  /// write where their entries said. On Linux 6.1 that happens on the thread of
  /// the ring, after its descriptor was closed.
  pub(crate) fn finish_orphans(&self) -> usize {
    let mut world = self.0.borrow_mut();
    let orphans = core::mem::take(&mut world.orphans);
    for request in &orphans {
      match request.wanted {
        // A connect has read its address when it began.
        Wanted::Ready(_) | Wanted::Peer { .. } => {}
        Wanted::Bytes { into, len, .. } => scribble(into, len),
        Wanted::Space { from, len } => {
          // SAFETY: the ring has to keep the bytes for as long as the send has not
          // completed, and it never has.
          drop(unsafe { copy(from, len) });
        }
        Wanted::Buffers { group, .. } => {
          let buffers = world.orphaned.get_mut(&group).expect("its group");
          while let Some(Lent { at, len, .. }) = buffers.next() {
            buffers.used();
            scribble(at, len as usize);
          }
        }
        Wanted::Connection { address, len } => {
          // SAFETY: the ring has to keep the length for as long as the accept has
          // not completed, and it never has.
          let room = unsafe { len.read() };
          scribble(address, room as usize);
        }
      }
    }
    orphans.len()
  }

  /// The buffers of `group` that the kernel has.
  pub(crate) fn lent(&self, group: u16) -> Vec<Lent> {
    let world = self.0.borrow();
    let instance = world.instance.as_ref().expect("an instance");
    instance
      .groups
      .get(&group)
      .map_or_else(Vec::new, Buffers::all)
  }

  pub(crate) fn release(&self) -> Release {
    self.0.borrow().release
  }

  /// Refuses the `nth` call of this kind, counted from 1, with `errno`.
  pub(crate) fn refuse(&self, call: Call, nth: u32, errno: Errno) {
    self.0.borrow_mut().refused.insert((call, nth), errno);
  }

  /// Leaves `features` out of what a setup reports.
  pub(crate) fn lack(&self, features: IoringFeatureFlags) {
    self.0.borrow_mut().lacking = features;
  }

  /// Is a kernel without `operation`.
  pub(crate) fn go_without(&self, operation: IoringOp) {
    self.0.borrow_mut().without.push(operation);
  }

  /// Changes what a setup reports.
  pub(crate) fn twist(&self, twist: fn(&mut io_uring_params)) {
    self.0.borrow_mut().twist = Some(twist);
  }

  /// How often `call` was made.
  pub(crate) fn calls(&self, call: Call) -> u32 {
    self.0.borrow().calls.get(&call).copied().unwrap_or(0)
  }

  /// How many descriptors are open.
  pub(crate) fn open(&self) -> usize {
    self.0.borrow().files.open.iter().flatten().count()
  }

  /// Whether an instance is still alive.
  pub(crate) fn has_instance(&self) -> bool {
    self.0.borrow().instance.is_some()
  }

  /// A new counter at zero.
  pub(crate) fn new_counter(&self) -> SimFd {
    self.fd(Kind::Counter(0))
  }

  /// A pair of Unix sockets, as `socketpair(2)` makes.
  pub(crate) fn pair(&self) -> (SimFd, SimFd) {
    self.stream(false)
  }

  /// Both ends of a TCP connection.
  pub(crate) fn connection(&self) -> (SimFd, SimFd) {
    self.stream(true)
  }

  fn stream(&self, tcp: bool) -> (SimFd, SimFd) {
    let first = self.0.borrow().files.all.len();
    let ends = [first + 1, first].map(|peer| self.fd(Kind::stream(peer, tcp)));
    ends.into()
  }

  /// A new listener, without a connection: for TCP, or for Unix sockets.
  pub(crate) fn listener(&self, tcp: bool) -> SimFd {
    self.listener_for(usize::MAX, tcp)
  }

  /// A new listener that has room for so many connections. Those that come then
  /// have to wait until one is accepted.
  pub(crate) fn listener_for(&self, room: usize, tcp: bool) -> SimFd {
    // Every listener has a port of its own.
    let port = 1024 + self.0.borrow().files.all.len() as u16;
    self.fd(Kind::Listener {
      waiting: VecDeque::new(),
      tcp,
      room,
      address: (Ipv4Addr::LOCALHOST, port).into(),
    })
  }

  /// Where a listener listens.
  pub(crate) fn address(&self, listener: &SimFd) -> SocketAddr {
    let world = self.0.borrow();
    let id = world.files.find(listener.number).expect("an open listener");
    match world.files.all[id].kind {
      Kind::Listener { address, .. } => address,
      _ => panic!("not a listener"),
    }
  }

  /// A TCP socket without a connection.
  pub(crate) fn socket(&self) -> SimFd {
    self.fd(Kind::Unconnected)
  }

  /// Accepts the oldest connection that waits in a listener.
  pub(crate) fn accept(&self, listener: &SimFd) -> SimFd {
    let mut world = self.0.borrow_mut();
    let id = world.files.find(listener.number).expect("an open listener");
    let Kind::Listener { waiting, .. } = &mut world.files.all[id].kind else {
      panic!("not a listener");
    };
    let (near, _) = waiting.pop_front().expect("a connection");
    let number = world.files.describe(near);
    drop(world);
    SimFd {
      number,
      kernel: self.clone(),
    }
  }

  /// Connects to a listener, from `address`: the bytes of a `sockaddr`. Returns
  /// the peer's end. The other one waits to be accepted.
  pub(crate) fn connect(&self, listener: &SimFd, address: &[u8]) -> SimFd {
    let mut world = self.0.borrow_mut();
    let id = world.files.find(listener.number).expect("an open listener");
    let near = world.files.all.len();
    let Kind::Listener { waiting, tcp, .. } = &mut world.files.all[id].kind else {
      panic!("not a listener");
    };
    waiting.push_back((near, address.to_vec()));
    let tcp = *tcp;
    // The listener holds it.
    world.files.all.push(File {
      kind: Kind::stream(near + 1, tcp),
      holders: 1,
    });
    let far = world.files.add(Kind::stream(near, tcp));
    world.files.changed.push(id);
    world.wake();
    drop(world);
    SimFd {
      number: far,
      kernel: self.clone(),
    }
  }

  fn fd(&self, kind: Kind) -> SimFd {
    SimFd {
      number: self.0.borrow_mut().files.add(kind),
      kernel: self.clone(),
    }
  }

  /// Adds one to a counter.
  pub(crate) fn signal(&self, counter: &SimFd) {
    self.0.borrow_mut().signal(counter.number);
  }

  /// Adds one to a counter as soon as a call waits.
  pub(crate) fn signal_soon(&self, counter: &SimFd) {
    let soon = Soon::Signal(counter.number);
    self.0.borrow_mut().soon.push_back(soon);
  }

  /// Takes what a counter holds: nothing if it is at zero.
  pub(crate) fn empty(&self, counter: &SimFd) -> Option<u64> {
    let mut world = self.0.borrow_mut();
    let id = world.files.find(counter.number)?;
    match &mut world.files.all[id].kind {
      Kind::Counter(count) if *count > 0 => Some(core::mem::take(count)),
      _ => None,
    }
  }

  /// Sends `bytes` into one end of a stream.
  pub(crate) fn send(&self, end: &SimFd, bytes: &[u8]) {
    let mut world = self.0.borrow_mut();
    let id = world.files.find(end.number).expect("an open end");
    let Kind::Stream { peer, .. } = world.files.all[id].kind else {
      panic!("not a stream");
    };
    if let Kind::Stream { inbox, .. } = &mut world.files.all[peer].kind {
      inbox.extend(bytes);
    }
    world.files.changed.push(peer);
    world.wake();
  }

  /// Sends from one end of a stream until the other one has no room.
  pub(crate) fn fill(&self, end: &SimFd) {
    let mut world = self.0.borrow_mut();
    let id = world.files.find(end.number).expect("an open end");
    let Kind::Stream { peer, .. } = world.files.all[id].kind else {
      panic!("not a stream");
    };
    if let Kind::Stream { inbox, .. } = &mut world.files.all[peer].kind {
      let len = inbox.len().max(SPACE);
      inbox.resize(len, b'.');
    }
    world.files.changed.push(peer);
    world.wake();
  }

  /// Reads up to `most` bytes from one end of a stream.
  pub(crate) fn read(&self, end: &SimFd, most: usize) -> Vec<u8> {
    let mut world = self.0.borrow_mut();
    let id = world.files.find(end.number).expect("an open end");
    let Kind::Stream { inbox, peer, .. } = &mut world.files.all[id].kind else {
      panic!("not a stream");
    };
    let (count, peer) = (most.min(inbox.len()), *peer);
    let bytes = inbox.drain(..count).collect();
    world.files.changed.push(peer);
    world.wake();
    bytes
  }

  /// Closes one end of a TCP connection, and resets it for the other.
  pub(crate) fn reset(&self, end: SimFd) {
    let mut world = self.0.borrow_mut();
    let id = world.files.find(end.number).expect("an open end");
    let Kind::Stream {
      peer, tcp: true, ..
    } = world.files.all[id].kind
    else {
      panic!("not TCP");
    };
    if let Kind::Stream { gone, broken, .. } = &mut world.files.all[peer].kind {
      (*gone, *broken) = (Some(Gone::Reset), true);
    }
    // The peer is woken twice: its state has changed, and it has an error. The
    // other time is when the descriptor closes, behind this.
    world.files.changed.push(peer);
    world.wake();
  }

  /// Whether a read from this end of a stream finds that the other one is gone.
  pub(crate) fn at_end(&self, end: &SimFd) -> bool {
    let world = self.0.borrow();
    let id = world.files.find(end.number).expect("an open end");
    matches!(&world.files.all[id].kind,
      Kind::Stream { inbox, gone: Some(_), .. } if inbox.is_empty())
  }

  /// How many bytes one end of a stream has not read.
  pub(crate) fn unread(&self, end: &SimFd) -> usize {
    let world = self.0.borrow();
    let id = world.files.find(end.number).expect("an open end");
    match &world.files.all[id].kind {
      Kind::Stream { inbox, .. } => inbox.len(),
      _ => panic!("not a stream"),
    }
  }

  /// Whether the other end of a stream is closed.
  pub(crate) fn is_alone(&self, end: &SimFd) -> bool {
    let world = self.0.borrow();
    let id = world.files.find(end.number).expect("an open end");
    matches!(&world.files.all[id].kind, Kind::Stream { deaf: true, .. })
  }
}

impl World {
  /// Counts a call, and refuses it if a test wants that.
  fn call(&mut self, call: Call) -> Result<(), Errno> {
    let nth = self.calls.entry(call).or_insert(0);
    *nth += 1;
    match self.refused.get(&(call, *nth)) {
      Some(&errno) => Err(errno),
      None => Ok(()),
    }
  }

  fn signal(&mut self, counter: RawFd) {
    let Some(id) = self.files.find(counter) else {
      panic!("a signal for a counter that is closed");
    };
    let Kind::Counter(count) = &mut self.files.all[id].kind else {
      panic!("not a counter");
    };
    *count += 1;
    self.files.changed.push(id);
    self.wake();
  }

  /// Tells the instance which files have changed.
  fn wake(&mut self) {
    match &mut self.instance {
      Some(instance) => instance.wake(&mut self.files),
      None => self.files.changed.clear(),
    }
  }

  /// Drops one of the references that keep the instance alive. With the last
  /// one, its requests go, and what they held.
  fn let_go(&mut self) {
    let Some(instance) = &mut self.instance else {
      panic!("no instance");
    };
    instance.holders -= 1;
    if instance.holders == 0 {
      for request in core::mem::take(&mut instance.requests).into_values() {
        self.files.release(request.file);
        self.orphans.push(request);
      }
      self.orphaned = core::mem::take(&mut instance.groups);
      self.instance = None;
      self.wake();
    }
  }
}

impl Kernel for Sim {
  type Fd = SimFd;

  fn number(&self, fd: &SimFd) -> RawFd {
    fd.number
  }

  fn setup(&self, entries: u32, params: &mut io_uring_params) -> Result<SimFd, Errno> {
    let mut world = self.0.borrow_mut();
    world.call(Call::Setup)?;
    assert!(world.instance.is_none(), "one instance for each kernel");
    let instance = Engine::new(world.release, entries, params)?;
    params.features =
      (IoringFeatureFlags::SINGLE_MMAP | IoringFeatureFlags::NODROP | IoringFeatureFlags::EXT_ARG)
        .difference(world.lacking);
    if let Some(twist) = world.twist {
      twist(params);
    }
    world.instance = Some(instance);
    drop(world);
    Ok(self.fd(Kind::Ring))
  }

  fn map(&self, _ring: &SimFd, area: Area, len: usize) -> Result<NonNull<u8>, Errno> {
    let mut world = self.0.borrow_mut();
    world.call(Call::Map)?;
    let instance = world.instance.as_mut().ok_or(Errno::BADF)?;
    let block = match area {
      Area::Queues => &mut instance.queues,
      Area::Entries => &mut instance.entries,
    };
    let block = block.as_mut().ok_or(Errno::INVAL)?;
    if len > block.layout.size() {
      return Err(Errno::INVAL);
    }
    assert!(block.mapped.is_none(), "mapped twice");
    block.mapped = Some(len);
    let at = block.at;
    instance.holders += 1;
    Ok(at)
  }

  unsafe fn unmap(&self, at: NonNull<u8>, len: usize) {
    let mut world = self.0.borrow_mut();
    let instance = world.instance.as_mut().expect("an instance to unmap");
    let block = [&mut instance.queues, &mut instance.entries]
      .into_iter()
      .find(|block| block.as_ref().is_some_and(|block| block.at == at))
      .expect("the address of a mapping");
    let block = block.take().expect("found just now");
    assert_eq!(block.mapped, Some(len), "the length of the mapping");
    // The memory goes now, though the kernel's own view of it would stay. So
    // whoever still uses it from this side is caught.
    drop(block);
    world.let_go();
  }

  unsafe fn register(
    &self,
    _ring: &SimFd,
    op: IoringRegisterOp,
    arg: *mut c_void,
    count: u32,
  ) -> Result<u32, Errno> {
    let mut world = self.0.borrow_mut();
    world.call(Call::Register)?;
    match op {
      IoringRegisterOp::RegisterProbe => {
        for operation in OPERATIONS {
          if !world.without.contains(&operation) {
            // SAFETY: the caller's.
            unsafe { report(operation, arg, count) };
          }
        }
        Ok(0)
      }
      IoringRegisterOp::RegisterIowqMaxWorkers => {
        assert_eq!(count, 2);
        // SAFETY: the caller's memory holds two numbers.
        let limits = unsafe { arg.cast::<[u32; 2]>().read() };
        assert_eq!(limits, [1, 1], "at most one worker of each kind");
        // SAFETY: as above, and the caller lets the kernel write there. The real
        // one answers with the limits of before.
        unsafe { arg.cast::<[u32; 2]>().write([64, 4096]) };
        Ok(0)
      }
      IoringRegisterOp::RegisterIowqAff => {
        assert_eq!(count as usize, size_of::<CpuSet>());
        // SAFETY: the caller's memory holds a mask.
        let mask = unsafe { arg.cast::<CpuSet>().read() };
        assert!(mask == near(), "the processors of the calling thread");
        Ok(0)
      }
      IoringRegisterOp::RegisterPbufRing => {
        assert_eq!(count, 1);
        // SAFETY: the caller's memory describes a ring of buffers.
        let buffers = unsafe { arg.cast::<io_uring_buf_reg>().read() };
        let instance = world.instance.as_mut().ok_or(Errno::BADF)?;
        instance.register_buffers(&buffers)
      }
      other => panic!("the ring does not make this registration: {other:?}"),
    }
  }

  unsafe fn enter(
    &self,
    _ring: &SimFd,
    submit: u32,
    at_least: u32,
    flags: IoringEnterFlags,
    within: Option<Duration>,
  ) -> Result<u32, Errno> {
    let world = &mut *self.0.borrow_mut();
    world.call(Call::Enter)?;
    assert!(!world.rules.panic, "this call was to be a panic");
    let instance = world.instance.as_mut().ok_or(Errno::BADF)?;
    if instance.owner != thread::current().id() {
      return Err(Errno::EXIST);
    }
    instance.rules = world.rules;
    let mut taken = 0;
    if submit > 0 {
      // Without memory for a request the kernel stops, and takes no more.
      let wanted = if instance.choices.rarely() {
        instance.choices.of(submit as usize) as u32
      } else {
        submit
      };
      taken = instance.submit(&mut world.files, wanted);
      if taken == 0 && wanted < submit {
        return Err(Errno::AGAIN);
      }
      if taken != submit {
        return Ok(taken);
      }
    }
    if !flags.contains(IoringEnterFlags::GETEVENTS) {
      return Ok(taken);
    }
    if taken > 0 {
      instance.run(&mut world.files, at_least, Pass::BeforeTheWait);
    }
    match world.wait(at_least, within) {
      // A failed wait does not hide what was submitted.
      Err(errno) if taken == 0 => Err(errno),
      _ => Ok(taken),
    }
  }

  fn affinity(&self) -> Result<CpuSet, Errno> {
    self.0.borrow_mut().call(Call::Affinity)?;
    Ok(near())
  }

  fn descriptor_limit(&self) -> Option<u64> {
    self.0.borrow().descriptors
  }

  fn counter(&self) -> Result<SimFd, Errno> {
    self.0.borrow_mut().call(Call::Counter)?;
    Ok(self.new_counter())
  }

  fn take(&self, counter: &SimFd) -> Result<u64, Errno> {
    self.empty(counter).ok_or(Errno::AGAIN)
  }

  fn now(&self) -> u64 {
    self.0.borrow().clock
  }

  fn page_size(&self) -> usize {
    PAGE
  }

  fn is_tcp(&self, fd: &SimFd) -> bool {
    let world = self.0.borrow();
    let id = world.files.find(fd.number).expect("an open descriptor");
    match world.files.all[id].kind {
      Kind::Stream { tcp, .. } | Kind::Listener { tcp, .. } => tcp,
      Kind::Unconnected | Kind::Connecting => true,
      Kind::Counter(_) | Kind::Ring => false,
    }
  }

  fn shutdown(&self, fd: &SimFd, how: Shutdown) -> Result<(), Errno> {
    let mut world = self.0.borrow_mut();
    let id = world.files.find(fd.number).expect("an open descriptor");
    let (peer, tcp) = match world.files.all[id].kind {
      Kind::Stream { peer, tcp, .. } => (peer, tcp),
      Kind::Unconnected => return Err(Errno::NOTCONN),
      Kind::Connecting | Kind::Listener { .. } => panic!("this shutdown is not simulated"),
      Kind::Counter(_) | Kind::Ring => return Err(Errno::NOTSOCK),
    };
    if how != Shutdown::Read {
      world.files.send_no_more(id);
      world.files.find_the_end(peer, Gone::Closed);
    }
    if how != Shutdown::Write {
      world.files.find_the_end(id, Gone::Unheard);
      // TCP does not tell the other side that nobody reads any more.
      if !tcp {
        world.files.send_no_more(peer);
      }
    }
    world.wake();
    Ok(())
  }

  unsafe fn own(&self, number: RawFd) -> SimFd {
    let known = self.0.borrow().files.find(number);
    assert!(known.is_some(), "a descriptor that nobody has made");
    SimFd {
      number,
      kernel: self.clone(),
    }
  }
}

/// The length of a page of this kernel.
const PAGE: usize = 4096;

/// The operations that this kernel has.
const OPERATIONS: [IoringOp; 7] = [
  IoringOp::Nop,
  IoringOp::PollAdd,
  IoringOp::AsyncCancel,
  IoringOp::Recv,
  IoringOp::Accept,
  IoringOp::Send,
  IoringOp::Connect,
];

/// How many bytes one end of a stream holds before the other one has to wait.
const SPACE: usize = 6000;

/// Writes over the `len` bytes at `at`, as a request does that outlives its ring.
/// Whoever has freed them is caught.
fn scribble(at: *mut u8, len: usize) {
  for index in 0..len {
    // SAFETY: `index` is below the length that the ring gave.
    let place = unsafe { at.add(index) };
    // SAFETY: the ring has to keep the memory for as long as the request has not
    // completed, and it never has.
    unsafe { place.write(0xEE) };
  }
}

/// Says in the memory of a probe that there is `operation`.
///
/// # Safety
///
/// A header and `count` records lie at `arg`, and can be written.
unsafe fn report(operation: IoringOp, arg: *mut c_void, count: u32) {
  assert!((operation as u32) < count, "the probe is too short");
  // The flags of a record: after the header of 16 bytes and the records before
  // it, of 8 bytes each, and 2 bytes into its own.
  let offset = 16 + 8 * operation as usize + 2;
  // SAFETY: the record lies in the caller's memory.
  let flags = unsafe { arg.cast::<u8>().add(offset) };
  // SAFETY: as above, and the flags are aligned to their two bytes.
  unsafe { flags.cast::<u16>().write(1) };
}

/// The processors that the simulated thread may use.
fn near() -> CpuSet {
  let mut set = CpuSet::new();
  set.set(3);
  set
}

impl World {
  /// Waits until `at_least` completions are there, or for `within`.
  fn wait(&mut self, at_least: u32, within: Option<Duration>) -> Result<(), Errno> {
    let instance = self.instance.as_mut().expect("the caller's instance");
    let at_least = at_least.min(instance.completions);
    instance.run(&mut self.files, at_least, Pass::BeforeTheWait);
    instance.flush();
    if instance.unread() >= at_least {
      return Ok(());
    }
    let target = instance.read_by_ring().wrapping_add(at_least);
    let interrupted = instance.choices.rarely();
    let ended = loop {
      let has_work = self.instance.as_ref().is_some_and(Engine::has_work);
      let ended = if interrupted {
        Err(Errno::INTR)
      } else if within == Some(Duration::ZERO) {
        Err(Errno::TIME)
      } else if has_work {
        // It does not sleep yet.
        Ok(())
      } else if let Some(Soon::Signal(counter)) = self.soon.pop_front() {
        self.signal(counter);
        Ok(())
      } else if let Some(within) = within {
        self.clock += u64::try_from(within.as_nanos()).unwrap();
        Err(Errno::TIME)
      } else {
        panic!("nothing would ever end this wait")
      };
      let instance = self.instance.as_mut().expect("the caller's instance");
      let missing = target.wrapping_sub(instance.tail);
      instance.run(&mut self.files, missing, Pass::InTheWait);
      instance.flush();
      if ended.is_err() || instance.unread() >= at_least {
        break ended;
      }
    };
    let instance = self.instance.as_ref().expect("the caller's instance");
    if instance.unread() > 0 { Ok(()) } else { ended }
  }
}

/// One of the simulated kernel's descriptors, closed when it is dropped.
#[derive(Debug)]
pub(crate) struct SimFd {
  number: RawFd,
  kernel: Sim,
}

impl Drop for SimFd {
  fn drop(&mut self) {
    let mut world = self.kernel.0.borrow_mut();
    let id = world.files.find(self.number).expect("an open descriptor");
    if world.rules.no_early_close
      && let Some(instance) = &world.instance
      && !thread::panicking()
    {
      let named = instance
        .queued()
        .iter()
        .any(|(_, fd)| *fd == Some(self.number))
        || instance.requests.values().any(|it| it.fd == self.number);
      assert!(!named, "a descriptor is closed while an entry names it");
    }
    world.files.open[self.number as usize] = None;
    let instance = matches!(world.files.all[id].kind, Kind::Ring);
    world.files.release(id);
    if instance {
      world.let_go();
    }
    world.wake();
  }
}

/// The files, and the descriptors that name them.
#[derive(Debug, Default)]
struct Files {
  /// The file that each number names. The lowest free number is given out
  /// first, as in a process, so a closed one soon names something else.
  open: Vec<Option<usize>>,
  all: Vec<File>,
  /// The files to look at again: something happened to them.
  changed: Vec<usize>,
}

#[derive(Debug)]
struct File {
  kind: Kind,
  /// The descriptors and the requests that hold it.
  holders: u32,
}

#[derive(Debug)]
enum Kind {
  Counter(u64),
  Stream {
    /// The other end, which is a file too.
    peer: usize,
    inbox: VecDeque<u8>,
    /// How the other end has gone, if it has, or that it sends no more.
    gone: Option<Gone>,
    /// Whether the other end is closed, so that nobody will read what comes.
    deaf: bool,
    /// Whether a send fails.
    broken: bool,
    /// Whether it is TCP, and not a Unix socket.
    tcp: bool,
  },
  Listener {
    /// The connections that wait to be accepted: this side's end of each, and
    /// the address of the other side.
    waiting: VecDeque<(usize, Vec<u8>)>,
    /// How many it has room for.
    room: usize,
    address: SocketAddr,
    tcp: bool,
  },
  /// A TCP socket without a connection.
  Unconnected,
  /// One that has asked for a connection, and has no answer. It stays so if the
  /// connect is cancelled.
  Connecting,
  Ring,
}

/// Why there is an end behind the last bytes of a stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gone {
  /// The other end is closed. A read finds the end.
  Closed,
  /// It has reset the connection. The next read behind the last bytes fails, and
  /// the ones after that find the end.
  Reset,
  /// It may still be there, but this end wants nothing more. A read finds the end.
  Unheard,
}

impl Gone {
  /// What a read finds behind the last bytes.
  fn read(gone: &mut Self) -> Result<i32, Errno> {
    match *gone {
      Self::Closed | Self::Unheard => Ok(0),
      Self::Reset => {
        *gone = Self::Closed;
        Err(Errno::CONNRESET)
      }
    }
  }

  /// Notes what has happened now. The first thing that the other end does counts.
  fn note(gone: &mut Option<Self>, now: Self) {
    if matches!(gone, None | Some(Self::Unheard)) {
      *gone = Some(now);
    }
  }
}

impl Kind {
  /// One end of a new stream, whose other end is `peer`.
  fn stream(peer: usize, tcp: bool) -> Self {
    Self::Stream {
      peer,
      inbox: VecDeque::new(),
      gone: None,
      deaf: false,
      broken: false,
      tcp,
    }
  }
}

impl Files {
  /// Adds a file, and opens a descriptor for it.
  fn add(&mut self, kind: Kind) -> RawFd {
    let id = self.all.len();
    self.all.push(File { kind, holders: 1 });
    self.describe(id)
  }

  /// Opens a descriptor for a file. It takes the place of one of the file's
  /// holders.
  fn describe(&mut self, id: usize) -> RawFd {
    let number = match self.open.iter().position(Option::is_none) {
      Some(number) => number,
      None => {
        self.open.push(None);
        self.open.len() - 1
      }
    };
    self.open[number] = Some(id);
    number as RawFd
  }

  fn find(&self, number: RawFd) -> Option<usize> {
    let number = usize::try_from(number).ok()?;
    self.open.get(number).copied().flatten()
  }

  fn hold(&mut self, id: usize) {
    self.all[id].holders += 1;
  }

  /// Lets go of a file. When nobody holds one end of a stream any more, the
  /// other end finds out. With a listener go the connections that wait in it.
  fn release(&mut self, id: usize) {
    self.all[id].holders -= 1;
    if self.all[id].holders > 0 {
      return;
    }
    match &mut self.all[id].kind {
      Kind::Stream { peer, inbox, .. } => {
        // Whoever closes an end without having read all resets the connection.
        let (peer, how) = (
          *peer,
          if inbox.is_empty() {
            Gone::Closed
          } else {
            Gone::Reset
          },
        );
        if let Kind::Stream {
          gone, deaf, broken, ..
        } = &mut self.all[peer].kind
        {
          Gone::note(gone, how);
          *deaf = true;
          *broken |= how == Gone::Reset;
        }
        self.changed.push(peer);
      }
      Kind::Listener { waiting, .. } => {
        for (near, _) in core::mem::take(waiting) {
          self.release(near);
        }
      }
      Kind::Counter(_) | Kind::Unconnected | Kind::Connecting | Kind::Ring => {}
    }
  }

  /// What this end of a stream sends from now on fails.
  fn send_no_more(&mut self, id: usize) {
    if let Kind::Stream { broken, .. } = &mut self.all[id].kind {
      *broken = true;
    }
    self.changed.push(id);
  }

  /// There is an end behind what has come in at this end of a stream.
  fn find_the_end(&mut self, id: usize, why: Gone) {
    if let Kind::Stream { gone, .. } = &mut self.all[id].kind {
      Gone::note(gone, why);
    }
    self.changed.push(id);
  }

  /// Whether what this end of a stream sends fails.
  fn sends_no_more(&self, id: usize) -> bool {
    matches!(self.all[id].kind, Kind::Stream { broken: true, .. })
  }

  /// The open listener at `address`.
  fn listener(&self, address: SocketAddr) -> Option<usize> {
    self.all.iter().position(|file| {
      let here = matches!(&file.kind, Kind::Listener { address: it, .. } if *it == address);
      here && file.holders > 0
    })
  }

  /// Whether a listener has room for another connection.
  fn takes_one_more(&self, listener: usize) -> bool {
    matches!(&self.all[listener].kind, Kind::Listener { waiting, room, .. } if waiting.len() < *room)
  }

  /// Whether one end of a stream has room for what the other one sends.
  fn has_room(&self, id: usize) -> bool {
    matches!(&self.all[id].kind, Kind::Stream { inbox, .. } if inbox.len() < SPACE)
  }

  /// What `poll(2)` would say about a file.
  fn ready(&self, id: usize) -> PollFlags {
    match &self.all[id].kind {
      Kind::Counter(0) => PollFlags::OUT,
      Kind::Counter(_) => PollFlags::IN | PollFlags::OUT,
      Kind::Stream {
        inbox,
        gone,
        peer,
        deaf,
        broken,
        tcp,
      } => {
        // TCP cannot know that the other end is closed, and not only silent.
        let hang_up = if *broken || *deaf && !*tcp {
          PollFlags::HUP
        } else {
          PollFlags::empty()
        };
        let end = PollFlags::IN | PollFlags::RDHUP | hang_up;
        let more = match gone {
          Some(Gone::Reset) => end | PollFlags::ERR,
          Some(Gone::Closed | Gone::Unheard) => end,
          None if inbox.is_empty() => PollFlags::empty(),
          None => PollFlags::IN,
        };
        // A Unix socket whose own direction has ended does not say that it is ready
        // for a send. TCP does.
        if *deaf || *broken && *tcp || self.has_room(*peer) {
          more | PollFlags::OUT
        } else {
          more
        }
      }
      Kind::Unconnected => PollFlags::OUT | PollFlags::HUP,
      Kind::Listener { waiting, .. } if waiting.is_empty() => PollFlags::empty(),
      Kind::Listener { .. } => PollFlags::IN,
      Kind::Connecting | Kind::Ring => PollFlags::empty(),
    }
  }
}

/// A block of page-aligned memory, zeroed.
#[derive(Debug)]
struct Block {
  at: NonNull<u8>,
  layout: Layout,
  /// The length that the ring has mapped.
  mapped: Option<usize>,
}

impl Block {
  fn new(len: usize) -> Self {
    let layout = Layout::from_size_align(len.next_multiple_of(4096), 4096).expect("a small layout");
    // SAFETY: the size is not zero, since every area has at least one entry.
    let at = unsafe { alloc_zeroed(layout) };
    let Some(at) = NonNull::new(at) else {
      handle_alloc_error(layout);
    };
    Self {
      at,
      layout,
      mapped: None,
    }
  }
}

impl Drop for Block {
  fn drop(&mut self) {
    // SAFETY: the block was allocated with this layout, and is freed once.
    unsafe { dealloc(self.at.as_ptr(), self.layout) };
  }
}

/// Where this kernel puts the parts of the queues: not where the real one does,
/// so that nobody can rely on that.
mod offset {
  pub(super) const CQ_TAIL: u32 = 0;
  pub(super) const SQ_FLAGS: u32 = 8;
  pub(super) const SQ_TAIL: u32 = 12;
  pub(super) const CQ_OVERFLOW: u32 = 64;
  pub(super) const SQ_HEAD: u32 = 68;
  pub(super) const CQ_HEAD: u32 = 128;
  pub(super) const COMPLETIONS: u32 = 192;
}

/// When the kernel runs deferred work.
#[derive(Clone, Copy, Debug)]
enum Pass {
  /// After the entries were taken, and again before the call starts to wait.
  BeforeTheWait,
  /// Each time that something has woken the call.
  InTheWait,
}

/// An instance, as its kernel keeps it.
#[derive(Debug)]
struct Engine {
  release: Release,
  /// The thread that may enter it.
  owner: ThreadId,
  queues: Option<Block>,
  entries: Option<Block>,
  /// Where the array of places lies, if there is one.
  array: Option<u32>,
  /// How many entries each queue has.
  submissions: u32,
  completions: u32,
  /// The next entry to take, and the next completion to post.
  head: u32,
  tail: u32,
  requests: BTreeMap<u64, Request>,
  next: u64,
  groups: BTreeMap<u16, Buffers>,
  /// The requests whose work waits for the ring's next call.
  work: VecDeque<u64>,
  /// The completions that did not fit.
  kept: VecDeque<Completion>,
  /// The completions that are collected first.
  staged: Vec<Completion>,
  /// The completions that are posted when a call is done with its entries, or with
  /// its deferred work.
  batch: Vec<Completion>,
  /// How many entries were taken.
  taken: u64,
  choices: Choices,
  rules: Rules,
  /// The descriptor and the mappings that keep it alive.
  holders: u32,
}

/// An operation in flight.
#[derive(Clone, Copy, Debug)]
struct Request {
  user_data: u64,
  /// The number that its entry named.
  fd: RawFd,
  file: usize,
  wanted: Wanted,
  state: State,
  /// How many events have woken it since it was last at work.
  wakes: u32,
}

#[derive(Clone, Copy, Debug)]
enum Wanted {
  Ready(PollFlags),
  Bytes {
    into: *mut u8,
    len: usize,
    /// Whether to wait for the file before the first try.
    wait_first: bool,
  },
  /// Bytes, into the next buffer of `group`. Or into one after another, each time
  /// that there are some, if it `goes_on`.
  Buffers {
    group: u16,
    goes_on: bool,
  },
  /// A connection, whose address goes to `address`, and its length to `len`.
  Connection {
    address: *mut u8,
    len: *mut u32,
  },
  /// Room for bytes at `from`, `len` of them.
  Space {
    from: *const u8,
    len: usize,
  },
  /// A connection to the listener at `to`.
  Peer {
    to: SocketAddr,
  },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
  /// It waits for its file.
  Armed,
  /// Its file was ready for this. The rest is done in the ring's next call.
  Woken(PollFlags),
  /// As `Woken`, and it will only say that it was cancelled.
  Cancelled,
  /// It is tried again in the ring's next call. Until then no cancel finds it.
  Retried,
}

impl Engine {
  /// Creates an instance as `io_uring_setup(2)` does.
  fn new(release: Release, entries: u32, params: &mut io_uring_params) -> Result<Self, Errno> {
    let needed = IoringSetupFlags::SINGLE_ISSUER
      | IoringSetupFlags::DEFER_TASKRUN
      | IoringSetupFlags::TASKRUN_FLAG
      | IoringSetupFlags::SUBMIT_ALL
      | IoringSetupFlags::CQSIZE;
    let without_array = params.flags.contains(IoringSetupFlags::NO_SQARRAY);
    if params.flags.difference(IoringSetupFlags::NO_SQARRAY) != needed {
      panic!("not the flags of the ring: {:?}", params.flags);
    }
    if without_array && !release.no_array {
      return Err(Errno::INVAL);
    }
    if !(1..=32_768).contains(&entries) || !(1..=65_536).contains(&params.cq_entries) {
      return Err(Errno::INVAL);
    }
    params.sq_entries = entries.next_power_of_two();
    params.cq_entries = params.cq_entries.next_power_of_two();
    if params.cq_entries < params.sq_entries {
      return Err(Errno::INVAL);
    }

    let mut len = offset::COMPLETIONS + 16 * params.cq_entries;
    let array = (!without_array).then_some(len);
    if array.is_some() {
      len += 4 * params.sq_entries;
    }
    params.sq_off.head = offset::SQ_HEAD;
    params.sq_off.tail = offset::SQ_TAIL;
    params.sq_off.flags = offset::SQ_FLAGS;
    params.sq_off.array = array.unwrap_or(0);
    params.cq_off.head = offset::CQ_HEAD;
    params.cq_off.tail = offset::CQ_TAIL;
    params.cq_off.overflow = offset::CQ_OVERFLOW;
    params.cq_off.cqes = offset::COMPLETIONS;

    let instance = Self {
      release,
      owner: thread::current().id(),
      queues: Some(Block::new(len as usize)),
      entries: Some(Block::new(64 * params.sq_entries as usize)),
      array,
      submissions: params.sq_entries,
      completions: params.cq_entries,
      // The real kernel starts at 0, and gets to the end of the range only
      // after four thousand million entries.
      head: u32::MAX - 2,
      tail: u32::MAX - 5,
      requests: BTreeMap::new(),
      next: 0,
      groups: BTreeMap::new(),
      work: VecDeque::new(),
      kept: VecDeque::new(),
      staged: Vec::new(),
      batch: Vec::new(),
      taken: 0,
      choices: Choices::default(),
      rules: Rules::default(),
      holders: 1,
    };
    for (at, start) in [
      (offset::SQ_HEAD, instance.head),
      (offset::SQ_TAIL, instance.head),
      (offset::CQ_HEAD, instance.tail),
      (offset::CQ_TAIL, instance.tail),
    ] {
      let word = instance.word(at).expect("allocated just now");
      word.store(start, Ordering::Relaxed);
    }
    Ok(instance)
  }

  /// A shared word, while the ring has not unmapped it.
  fn word(&self, offset: u32) -> Option<Word> {
    let block = self.queues.as_ref()?;
    // SAFETY: every offset lies before the completion entries, in the block.
    let at = unsafe { block.at.add(offset as usize) };
    // SAFETY: the word is aligned, and both sides access it as an atomic alone.
    Some(unsafe { Word::new(at.cast::<AtomicU32>()) })
  }

  fn load(&self, offset: u32) -> u32 {
    let word = self.word(offset).expect("the queues are mapped");
    word.load(Ordering::Acquire)
  }

  fn raise(&self, flag: IoringSqFlags) {
    if let Some(word) = self.word(offset::SQ_FLAGS) {
      word.store(
        word.load(Ordering::Relaxed) | flag.bits(),
        Ordering::Relaxed,
      );
    }
  }

  fn lower(&self, flag: IoringSqFlags) {
    if let Some(word) = self.word(offset::SQ_FLAGS) {
      word.store(
        word.load(Ordering::Relaxed) & !flag.bits(),
        Ordering::Relaxed,
      );
    }
  }

  fn read_by_ring(&self) -> u32 {
    self.load(offset::CQ_HEAD)
  }

  /// How many completions the ring has not read.
  fn unread(&self) -> u32 {
    self.tail.wrapping_sub(self.read_by_ring())
  }

  /// Takes up to `limit` entries. Returns how many it took.
  fn submit(&mut self, files: &mut Files, limit: u32) -> u32 {
    let queued = self.load(offset::SQ_TAIL).wrapping_sub(self.head);
    let taken = limit.min(self.submissions).min(queued);
    for _ in 0..taken {
      let place = self.head & (self.submissions - 1);
      let index = match self.array {
        Some(array) => self.read::<u32>(array + 4 * place),
        None => place,
      };
      assert!(index < self.submissions, "the array names no entry");
      self.take(files, index);
      self.head = self.head.wrapping_add(1);
      self.taken += 1;
    }
    self.post_batch();
    let word = self
      .word(offset::SQ_HEAD)
      .expect("the queues are mapped while entries are taken");
    word.store(self.head, Ordering::Release);
    taken
  }

  /// Reads a value of the area with the queues that this side alone reads.
  fn read<T: Copy>(&self, offset: u32) -> T {
    let block = self.queues.as_ref().expect("the queues are mapped");
    assert!(offset as usize + size_of::<T>() <= block.layout.size());
    // SAFETY: it lies inside the block.
    let at = unsafe { block.at.add(offset as usize) };
    // SAFETY: it is aligned, and was zeroed or written by the ring before the
    // tail that let this side see it.
    unsafe { at.cast::<T>().read() }
  }

  /// Takes the entry at `index`: tests it as the kernel does, and starts it.
  fn take(&mut self, files: &mut Files, index: u32) {
    let block = self.entries.as_ref().expect("the entries are mapped");
    // SAFETY: `index` is below the number of entries, all in the block.
    let at = unsafe { block.at.cast::<io_uring_sqe>().add(index as usize) };
    // SAFETY: the operation is the entry's first byte, which the ring wrote.
    let number = unsafe { at.cast::<u8>().read() };
    if !OPERATIONS.into_iter().any(|op| op as u8 == number) {
      assert!(
        number >= 200,
        "operation {number} is one that this kernel does not simulate"
      );
      // SAFETY: the number lies 32 bytes into the entry, which the ring wrote.
      let user_data = unsafe { at.cast::<u64>().add(4) };
      // SAFETY: as above.
      let user_data = unsafe { user_data.read() };
      self.batch.push(completed(user_data, Err(Errno::INVAL)));
      return;
    }
    // SAFETY: the ring wrote the whole entry, and its operation is a known one.
    let entry = unsafe { at.read() };
    let user_data = entry.user_data.u64_();
    if let Some(result) = self.start(files, &entry).transpose() {
      self.batch.push(completed(user_data, result));
    }
  }

  /// The entries that the ring has published and the kernel has not taken: the
  /// number that each one carries, and the descriptor that it names, if any.
  fn queued(&self) -> Vec<(u64, Option<RawFd>)> {
    let Some(block) = &self.entries else {
      return Vec::new();
    };
    let count = self.load(offset::SQ_TAIL).wrapping_sub(self.head);
    let mut queued = Vec::new();
    for place in 0..count {
      let index = self.head.wrapping_add(place) & (self.submissions - 1);
      // SAFETY: `index` is below the number of entries, all in the block.
      let at = unsafe { block.at.cast::<io_uring_sqe>().add(index as usize) };
      // SAFETY: the ring wrote the whole entry before the tail that covers it.
      let entry = unsafe { at.read() };
      let names_a_file = matches!(
        entry.opcode,
        IoringOp::PollAdd | IoringOp::Recv | IoringOp::Accept | IoringOp::Send | IoringOp::Connect
      );
      queued.push((entry.user_data.u64_(), names_a_file.then_some(entry.fd)));
    }
    queued
  }

  /// Starts an operation. Returns its result if it is over at once.
  fn start(&mut self, files: &mut Files, entry: &io_uring_sqe) -> Result<Option<i32>, Errno> {
    let fields = Fields::of(entry);
    let selects = entry.flags == IoringSqeFlags::BUFFER_SELECT;
    if !(entry.flags.is_empty() || selects && entry.opcode == IoringOp::Recv) {
      return Err(Errno::INVAL);
    }
    if entry.personality != 0 {
      return Err(Errno::INVAL);
    }
    match entry.opcode {
      IoringOp::Nop => {
        if fields.priority != 0 || fields.flags != 0 {
          return Err(Errno::INVAL);
        }
        fields.nothing_left_over(&["offset", "address", "len", "buffer", "file"]);
        Ok(Some(0))
      }
      IoringOp::PollAdd => {
        if fields.priority != 0 || fields.buffer != 0 || fields.offset != 0 {
          return Err(Errno::INVAL);
        }
        if fields.address != 0 || fields.len != 0 {
          return Err(Errno::INVAL);
        }
        fields.nothing_left_over(&["file"]);
        let events = if cfg!(target_endian = "big") {
          fields.flags.rotate_left(16)
        } else {
          fields.flags
        };
        // The bits have another integer type where rustix goes through libc.
        let events = PollFlags::from_bits_retain(events as _);
        let file = files.find(entry.fd).ok_or(Errno::BADF)?;
        Ok(self.begin(
          files,
          Request {
            user_data: entry.user_data.u64_(),
            fd: entry.fd,
            file,
            wanted: Wanted::Ready(with_trouble(events)),
            state: State::Armed,
            wakes: 0,
          },
        ))
      }
      IoringOp::AsyncCancel => {
        if fields.priority != 0 || fields.offset != 0 || fields.file != 0 {
          return Err(Errno::INVAL);
        }
        fields.nothing_left_over(&["len", "buffer"]);
        let flags = IoringAsyncCancelFlags::from_bits_retain(fields.flags);
        if self.rules.no_cancel {
          return Err(Errno::NOENT);
        }
        if flags == IoringAsyncCancelFlags::ANY {
          return Ok(Some(self.cancel(|_| true) as i32));
        }
        assert!(flags.is_empty(), "the ring does not cancel in this way");
        let mut found = false;
        self.cancel(|request| {
          !found && request.user_data == fields.address && {
            found = true;
            true
          }
        });
        if found {
          Ok(Some(0))
        } else {
          Err(Errno::NOENT)
        }
      }
      IoringOp::Recv if selects => {
        let flags = IoringRecvFlags::from_bits_retain(fields.priority);
        let goes_on = flags.contains(IoringRecvFlags::MULTISHOT);
        assert_eq!(
          flags.difference(IoringRecvFlags::MULTISHOT),
          IoringRecvFlags::POLL_FIRST
        );
        // Some releases take a length here, as a limit.
        if fields.offset != 0 || fields.file != 0 || fields.len != 0 {
          return Err(Errno::INVAL);
        }
        fields.nothing_left_over(&["address", "flags"]);
        let file = files.find(entry.fd).ok_or(Errno::BADF)?;
        Ok(self.begin(
          files,
          Request {
            user_data: entry.user_data.u64_(),
            fd: entry.fd,
            file,
            wanted: Wanted::Buffers {
              group: fields.buffer,
              goes_on,
            },
            state: State::Armed,
            wakes: 0,
          },
        ))
      }
      IoringOp::Accept => {
        if fields.priority != 0 || fields.len != 0 || fields.buffer != 0 || fields.file != 0 {
          return Err(Errno::INVAL);
        }
        assert_eq!(fields.flags, SocketFlags::CLOEXEC.bits());
        let file = files.find(entry.fd).ok_or(Errno::BADF)?;
        Ok(self.begin(
          files,
          Request {
            user_data: entry.user_data.u64_(),
            fd: entry.fd,
            file,
            wanted: Wanted::Connection {
              address: fields.pointer,
              len: fields.second.cast(),
            },
            state: State::Armed,
            wakes: 0,
          },
        ))
      }
      IoringOp::Recv => {
        if fields.offset != 0 || fields.file != 0 {
          return Err(Errno::INVAL);
        }
        fields.nothing_left_over(&["buffer", "flags"]);
        let priority = IoringRecvFlags::from_bits_retain(fields.priority);
        assert!(IoringRecvFlags::POLL_FIRST.contains(priority));
        let file = files.find(entry.fd).ok_or(Errno::BADF)?;
        Ok(self.begin(
          files,
          Request {
            user_data: entry.user_data.u64_(),
            fd: entry.fd,
            file,
            wanted: Wanted::Bytes {
              into: fields.pointer,
              len: fields.len as usize,
              wait_first: priority.contains(IoringRecvFlags::POLL_FIRST),
            },
            state: State::Armed,
            wakes: 0,
          },
        ))
      }
      IoringOp::Send => {
        if fields.priority != 0 || fields.offset != 0 || fields.file != 0 {
          return Err(Errno::INVAL);
        }
        fields.nothing_left_over(&["buffer"]);
        assert_eq!(fields.flags, SendFlags::NOSIGNAL.bits());
        let file = files.find(entry.fd).ok_or(Errno::BADF)?;
        Ok(self.begin(
          files,
          Request {
            user_data: entry.user_data.u64_(),
            fd: entry.fd,
            file,
            wanted: Wanted::Space {
              from: fields.pointer.cast_const(),
              len: fields.len as usize,
            },
            state: State::Armed,
            wakes: 0,
          },
        ))
      }
      IoringOp::Connect => {
        if fields.len != 0 || fields.buffer != 0 || fields.flags != 0 || fields.file != 0 {
          return Err(Errno::INVAL);
        }
        fields.nothing_left_over(&["priority"]);
        let file = files.find(entry.fd).ok_or(Errno::BADF)?;
        assert_eq!(fields.offset, 16, "only IPv4 is simulated");
        // SAFETY: the entry names so many bytes, which can be read until its
        // completion.
        let address = unsafe { copy(fields.pointer.cast_const(), 16) };
        let port = u16::from_be_bytes([address[2], address[3]]);
        let ip: [u8; 4] = address[4..8].try_into().expect("four bytes");
        assert_eq!(address[..2], 2_u16.to_ne_bytes());
        Ok(self.begin(
          files,
          Request {
            user_data: entry.user_data.u64_(),
            fd: entry.fd,
            file,
            wanted: Wanted::Peer {
              to: (ip, port).into(),
            },
            state: State::Armed,
            wakes: 0,
          },
        ))
      }
      other => unreachable!("{other:?} was refused before"),
    }
  }

  /// Cancels every request that `matches` and that a cancel can find. Returns
  /// how many there were.
  fn cancel(&mut self, mut matches: impl FnMut(&Request) -> bool) -> u32 {
    let mut count = 0;
    let mut kicked = Vec::new();
    for (&id, request) in &mut self.requests {
      if request.state == State::Retried || !matches(request) {
        continue;
      }
      count += 1;
      if request.state == State::Armed {
        kicked.push(id);
      }
      request.state = State::Cancelled;
    }
    for id in kicked {
      self.defer(id);
    }
    count
  }

  /// Leaves the rest of a request to the ring's next call.
  fn defer(&mut self, id: u64) {
    self.work.push_back(id);
    self.raise(IoringSqFlags::TASKRUN);
  }

  /// Tries a request for the first time. Returns its result, or keeps it, and
  /// its file with it.
  fn begin(&mut self, files: &mut Files, mut request: Request) -> Option<i32> {
    let id = self.next;
    let waits_first = match request.wanted {
      Wanted::Bytes { wait_first, .. } => wait_first,
      Wanted::Buffers { goes_on, .. } => !goes_on,
      Wanted::Ready(_) | Wanted::Connection { .. } | Wanted::Space { .. } | Wanted::Peer { .. } => {
        false
      }
    };
    if waits_first {
      // It waits for its file, and only then tries. If the file is ready while
      // it settles down to wait, the try is work for the ring's next call.
      let ready = files.ready(request.file);
      if ready.intersects(with_trouble(PollFlags::IN)) {
        request.state = State::Retried;
        self.defer(id);
      }
    } else if let Wanted::Buffers { .. } = request.wanted {
      // So does this one. But it goes on waiting while it works, and so a cancel
      // finds it at any time.
      let ready = files.ready(request.file) & with_trouble(PollFlags::IN);
      if !ready.is_empty() {
        request.state = State::Woken(ready);
        request.wakes = 1;
        self.defer(id);
      }
    } else if let Wanted::Peer { to } = request.wanted {
      let kind = &mut files.all[request.file].kind;
      let refusal = match kind {
        Kind::Unconnected => {
          *kind = Kind::Connecting;
          None
        }
        Kind::Connecting => Some(Errno::ALREADY),
        Kind::Stream { .. } | Kind::Listener { .. } => Some(Errno::ISCONN),
        Kind::Counter(_) | Kind::Ring => Some(Errno::NOTSOCK),
      };
      if let Some(errno) = refusal {
        return Some(-errno.raw_os_error());
      }
      // The peer answers while it settles down to wait, unless the listener has no
      // room.
      if files.listener(to).is_none_or(|id| files.takes_one_more(id)) {
        request.state = State::Retried;
        self.defer(id);
      }
    } else if let Some(result) = self.attempt(files, &request) {
      // Others can have waited for what it has done.
      self.wake(files);
      return Some(result);
    } else if !matches!(request.wanted, Wanted::Ready(_)) && self.choices.rarely() {
      // Something has come after the first try, and will be gone when the kernel
      // tries again.
      request.state = State::Retried;
      self.defer(id);
    }
    self.next += 1;
    files.hold(request.file);
    self.requests.insert(id, request);
    None
  }

  /// Wakes the requests whose files have changed. A listener wakes one accept
  /// alone each time, the oldest.
  fn wake(&mut self, files: &mut Files) {
    for file in core::mem::take(&mut files.changed) {
      let ready = files.ready(file);
      let mut woken = Vec::new();
      let mut accept_is_woken = false;
      for (&id, request) in &mut self.requests {
        if request.file != file {
          continue;
        }
        let events = match request.wanted {
          Wanted::Ready(events) => events,
          Wanted::Bytes { .. } | Wanted::Buffers { .. } | Wanted::Connection { .. } => {
            with_trouble(PollFlags::IN)
          }
          Wanted::Space { .. } | Wanted::Peer { .. } => with_trouble(PollFlags::OUT),
        };
        // The end of a direction wakes whoever waits, and names no event. The kernel
        // then tries again what waits once, ready or not. So a send finds out.
        let finds_out = matches!(request.wanted, Wanted::Space { .. });
        if !ready.intersects(events) && !(finds_out && files.sends_no_more(file)) {
          continue;
        }
        request.wakes += 1;
        let accepts = matches!(request.wanted, Wanted::Connection { .. });
        if request.state == State::Armed && !(accepts && accept_is_woken) {
          request.state = State::Woken(ready & events);
          woken.push(id);
          accept_is_woken |= accepts;
        }
      }
      for id in woken {
        self.defer(id);
      }
    }
  }

  /// Whether the ring's call has work to do.
  fn has_work(&self) -> bool {
    !self.work.is_empty() && !self.rules.no_deferred_work
  }

  /// Runs the work that waits for the ring's call. The releases that limit it
  /// run `at_least` items, or a batch if that is more, and leave the rest.
  fn run(&mut self, files: &mut Files, at_least: u32, pass: Pass) {
    if self.rules.no_deferred_work {
      return;
    }
    let at_most = match (self.release.batch, pass) {
      (None, _) => u32::MAX,
      (Some(batch), Pass::BeforeTheWait) => batch.max(at_least),
      (Some(_), Pass::InTheWait) => at_least,
    };
    let mut done = 0;
    while done < at_most && !self.work.is_empty() {
      let mut round = core::mem::take(&mut self.work);
      if self.release.newest_first {
        round.make_contiguous().reverse();
      }
      while done < at_most && !round.is_empty() {
        let next = self.choices.of(round.len());
        let id = round.remove(next).expect("one of those that are there");
        self.finish(files, id);
        done += 1;
      }
      // What is left comes before what has come meanwhile.
      round.append(&mut self.work);
      self.work = round;
      if done >= at_least && !self.release.newest_first {
        break;
      }
    }
    self.post_batch();
    if self.work.is_empty() {
      self.lower(IoringSqFlags::TASKRUN);
    }
  }

  /// Runs one item of work.
  fn finish(&mut self, files: &mut Files, id: u64) {
    let request = self.requests[&id];
    let last = match (request.state, request.wanted) {
      (State::Armed, _) => unreachable!("an armed request has no work"),
      (State::Cancelled, _) => Some(completed(request.user_data, Err(Errno::CANCELED))),
      (_, Wanted::Buffers { .. }) => match self.serve(files, id) {
        Pause::Over(last) => Some(last),
        Pause::Empty => None,
        Pause::Later => {
          self.defer(id);
          return;
        }
      },
      (State::Woken(ready), Wanted::Ready(_)) => {
        Some(completed(request.user_data, Ok(i32::from(ready.bits()))))
      }
      (State::Woken(_) | State::Retried, _) => self
        .attempt(files, &request)
        .map(|result| completed(request.user_data, Ok(result))),
    };
    match last {
      Some(completion) => {
        self.requests.remove(&id);
        files.release(request.file);
        self.wake(files);
        let given_up = match (request.state, request.wanted) {
          (State::Cancelled, Wanted::Ready(_)) => false,
          (State::Cancelled, _) => true,
          _ => completion.outcome() == Err(Errno::NOBUFS),
        };
        let hurries = self.release.newest_first && given_up;
        if self.release.ends_last && !hurries || self.choices.of(2) == 1 {
          self.batch.push(completion);
        } else {
          self.post(completion);
        }
      }
      None => {
        let request = self.requests.get_mut(&id).expect("still there");
        (request.state, request.wakes) = (State::Armed, 0);
      }
    }
  }

  /// Tries an operation. Returns its result, or nothing if it has to wait.
  fn attempt(&mut self, files: &mut Files, request: &Request) -> Option<i32> {
    match request.wanted {
      Wanted::Space { from, len } => self.send(files, request.file, from, len),
      Wanted::Peer { to } => connect(files, request.file, to),
      _ => attempt(files, request),
    }
  }

  /// Takes the `len` bytes at `from` for the other end of a stream, or as many as
  /// there is room for.
  fn send(&mut self, files: &mut Files, file: usize, from: *const u8, len: usize) -> Option<i32> {
    let refused = |errno: Errno| Some(-errno.raw_os_error());
    let Kind::Stream {
      peer,
      gone,
      deaf,
      broken,
      tcp,
      ..
    } = &mut files.all[file].kind
    else {
      return match files.all[file].kind {
        // It waits for the connection.
        Kind::Connecting => None,
        Kind::Unconnected => refused(Errno::PIPE),
        _ => refused(Errno::NOTSOCK),
      };
    };
    if *broken {
      // TCP tells whoever asks first that the connection was reset.
      let reset = *tcp && *gone == Some(Gone::Reset);
      if reset {
        *gone = Some(Gone::Closed);
      }
      return refused(if reset { Errno::CONNRESET } else { Errno::PIPE });
    }
    if *deaf {
      // TCP finds out only when the answer to these bytes comes.
      *broken = !*tcp || len > 0;
      return if *tcp {
        Some(len as i32)
      } else {
        refused(Errno::PIPE)
      };
    }
    let peer = *peer;
    if len == 0 {
      return Some(0);
    }
    if self.choices.rarely() {
      return refused([Errno::INTR, Errno::NOMEM][self.choices.of(2)]);
    }
    if !files.has_room(peer) {
      return None;
    }
    let Kind::Stream { inbox, .. } = &mut files.all[peer].kind else {
      unreachable!("the other end is a stream too");
    };
    let mut count = len.min(SPACE - inbox.len());
    if self.choices.rarely() {
      count = 1 + self.choices.of(count);
    }
    // SAFETY: the entry names `len` bytes, which can be read until its completion.
    inbox.extend(unsafe { copy(from, count) });
    files.changed.push(peer);
    Some(count as i32)
  }

  /// Lets a receive into the buffers of a group work.
  ///
  /// It works once for all the events that have woken it. Only if they were
  /// several, and the other end is gone, it works a second time. So one that is
  /// woken once, or finds something when it comes, can hand over the last bytes
  /// and then wait for ever: see [`receive`](Self::receive).
  fn serve(&mut self, files: &mut Files, id: u64) -> Pause {
    let request = self.requests[&id];
    let ready = files.ready(request.file);
    if request.wakes > 1 && !ready.contains(PollFlags::IN) {
      return Pause::Empty;
    }
    let again = request.wakes > 1 && ready.contains(PollFlags::RDHUP);
    if again {
      self.requests.get_mut(&id).expect("still there").wakes = 1;
    }
    match self.receive(files, &request) {
      Pause::Empty if again => self.receive(files, &request),
      pause => pause,
    }
  }

  /// Receives into the buffers of a group, a completion for each, until the
  /// socket is empty or something stops it.
  fn receive(&mut self, files: &mut Files, request: &Request) -> Pause {
    let Wanted::Buffers { group, goes_on } = request.wanted else {
      unreachable!("nobody else has a group");
    };
    let over = |result| Pause::Over(completed(request.user_data, result));
    if self.choices.rarely() {
      return self.stop(request, group);
    }
    // One round, and 32 more. Then the others have their turn.
    let rounds = if self.release.listens { 33 } else { u32::MAX };
    for _ in 0..rounds {
      let kind = &mut files.all[request.file].kind;
      if matches!(kind, Kind::Counter(_) | Kind::Ring) {
        return over(Err(Errno::NOTSOCK));
      }
      // It asks for a buffer first, and then looks whether there is something.
      let Some(buffer) = self.groups.get(&group).and_then(Buffers::next) else {
        return over(Err(Errno::NOBUFS));
      };
      let Kind::Stream {
        inbox, gone, tcp, ..
      } = kind
      else {
        return no_stream(kind).map_or(Pause::Empty, |errno| over(Err(errno)));
      };
      if inbox.is_empty() {
        return match gone {
          Some(gone) => over(Gone::read(gone)),
          None => Pause::Empty,
        };
      }
      let count = inbox.len().min(buffer.len as usize);
      // SAFETY: the ring has lent `len` bytes there, and `count` is no more.
      unsafe { fill(buffer.at, inbox.drain(..count)) };
      // If the other end is closed, TCP says that there is more behind the last
      // bytes. It says that it is empty after a reset, and before an end that its own
      // side has set. A Unix socket says so before any end.
      let says_so = if *tcp {
        *gone != Some(Gone::Closed)
      } else {
        self.release.unix_speaks
      };
      let empty = inbox.is_empty() && says_so;
      self.groups.get_mut(&group).expect("found just now").used();
      let bytes = filled(request.user_data, Ok(count as i32), buffer.number);
      if !goes_on || !self.post_if_there_is_room(with_more(bytes)) {
        return Pause::Over(bytes);
      }
      if empty && self.release.listens {
        return Pause::Empty;
      }
    }
    Pause::Later
  }

  /// Ends a receive for a reason of the kernel's own, or makes it wait for the
  /// others. An error can name the next buffer, and then either has used it up or
  /// not.
  fn stop(&mut self, request: &Request, group: u16) -> Pause {
    let next = self.groups.get(&group).and_then(Buffers::next);
    match (self.choices.of(4), next) {
      (0, _) | (2.., None) => Pause::Later,
      (1, _) => Pause::Over(completed(request.user_data, Err(Errno::CANCELED))),
      (choice, Some(buffer)) => {
        if choice == 2 {
          self.groups.get_mut(&group).expect("found just now").used();
        }
        Pause::Over(filled(request.user_data, Err(Errno::INTR), buffer.number))
      }
    }
  }

  /// Tells the kernel where the buffers of a group are lent.
  fn register_buffers(&mut self, buffers: &io_uring_buf_reg) -> Result<u32, Errno> {
    let at = buffers.ring_addr.ptr.cast::<u8>();
    let entries = NonNull::new(at).ok_or(Errno::FAULT)?;
    if !at.addr().is_multiple_of(PAGE) || !buffers.ring_entries.is_power_of_two() {
      return Err(Errno::INVAL);
    }
    if buffers.ring_entries >= 65_536 || buffers.flags != 0 || buffers.resv != [0; 3] {
      return Err(Errno::INVAL);
    }
    if self.groups.contains_key(&buffers.bgid) {
      return Err(Errno::EXIST);
    }
    // The kernel holds on to whole pages, so all of them have to be the ring's.
    let bytes = (16 * buffers.ring_entries as usize).next_multiple_of(PAGE);
    for page in (0..bytes).step_by(PAGE) {
      // SAFETY: the byte lies in the last page or before it.
      let last = unsafe { entries.add(page + PAGE - 1) };
      // SAFETY: the ring says that the memory is there. It is zeroed.
      assert_eq!(unsafe { last.read() }, 0);
    }
    // SAFETY: the ring says that so many entries are there, until it goes.
    let group = unsafe { Buffers::new(entries, buffers.ring_entries) };
    self.groups.insert(buffers.bgid, group);
    Ok(0)
  }

  /// Posts a completion, or keeps it while the queue is full. It comes behind the
  /// staged ones.
  fn post(&mut self, completion: Completion) {
    self.post_staged();
    self.post_now(completion);
  }

  /// Posts the completions that were held back, behind the staged ones.
  fn post_batch(&mut self) {
    self.post_staged();
    while !self.batch.is_empty() {
      let next = self.choices.of(self.batch.len());
      let completion = self.batch.remove(next);
      self.post_now(completion);
    }
  }

  fn post_staged(&mut self) {
    for completion in core::mem::take(&mut self.staged) {
      self.post_now(completion);
    }
  }

  fn post_now(&mut self, completion: Completion) {
    if !self.kept.is_empty() || self.unread() == self.completions {
      if self.rules.no_memory {
        let lost = self
          .word(offset::CQ_OVERFLOW)
          .expect("the queues are mapped");
        lost.store(lost.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
        return;
      }
      self.kept.push_back(completion);
      self.raise(IoringSqFlags::CQ_OVERFLOW);
      return;
    }
    self.write(completion);
  }

  /// Posts a completion behind which others of its entry are to come. If the
  /// kernel does not keep one of those, and there is no room, it says so.
  fn post_if_there_is_room(&mut self, completion: Completion) -> bool {
    if let Some(most) = self.release.stage
      && !self.rules.no_room_for_more
    {
      if self.staged.len() == most {
        self.post_staged();
      }
      let kept = !self.kept.is_empty();
      if !kept {
        self.staged.push(completion);
      }
      return !kept;
    }
    let full = !self.kept.is_empty() || self.unread() == self.completions;
    let room = !full && !self.rules.no_room_for_more;
    if room {
      self.write(completion);
    }
    room
  }

  fn write(&mut self, completion: Completion) {
    let block = self.queues.as_ref().expect("the queues are mapped");
    let index = (self.tail & (self.completions - 1)) as usize;
    let offset = offset::COMPLETIONS as usize + 16 * index;
    // SAFETY: `index` is below the number of completions, all in the block.
    let place = unsafe { block.at.add(offset) }.cast::<Completion>();
    // SAFETY: the place is aligned. The ring has read what was there, since the
    // queue was not full, and does not look at it before the tail has moved.
    unsafe { place.write(completion) };
    self.tail = self.tail.wrapping_add(1);
    let word = self.word(offset::CQ_TAIL).expect("the queues are mapped");
    word.store(self.tail, Ordering::Release);
  }

  /// Posts the completions that did not fit, as far as there is room now.
  fn flush(&mut self) {
    while self.unread() < self.completions {
      let Some(completion) = self.kept.pop_front() else {
        self.lower(IoringSqFlags::CQ_OVERFLOW);
        return;
      };
      self.write(completion);
    }
    if self.kept.is_empty() {
      self.lower(IoringSqFlags::CQ_OVERFLOW);
    }
  }
}

/// The completion of an entry.
fn completed(user_data: u64, result: Result<i32, Errno>) -> Completion {
  let result = result.unwrap_or_else(|errno| -errno.raw_os_error());
  Completion::new(user_data, result, IoringCqeFlags::empty())
}

/// The last completion of an entry, which names a buffer.
fn filled(user_data: u64, result: Result<i32, Errno>, buffer: u16) -> Completion {
  let result = result.unwrap_or_else(|errno| -errno.raw_os_error());
  let flags = IoringCqeFlags::BUFFER.bits() | u32::from(buffer) << 16;
  Completion::new(user_data, result, IoringCqeFlags::from_bits_retain(flags))
}

/// The same completion, when it is not the last one of its entry.
fn with_more(completion: Completion) -> Completion {
  let flags = completion.flags() | IoringCqeFlags::MORE;
  Completion::new(completion.user_data(), completion.result(), flags)
}

/// Writes `bytes` to `at`.
///
/// # Safety
///
/// So many bytes can be written there, and nobody else touches them.
unsafe fn fill(at: *mut u8, bytes: impl Iterator<Item = u8>) {
  for (index, byte) in bytes.enumerate() {
    // SAFETY: the caller's.
    let place = unsafe { at.add(index) };
    // SAFETY: the caller's.
    unsafe { place.write(byte) };
  }
}

/// What a receive that goes on does for now.
#[derive(Debug)]
enum Pause {
  /// Nothing any more. This is its last completion.
  Over(Completion),
  /// It waits, because its socket is empty.
  Empty,
  /// It goes on, but the others have their turn first.
  Later,
}

/// `events`, and what a poll reports whether it was asked to or not.
fn with_trouble(events: PollFlags) -> PollFlags {
  let hang_up = PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL;
  if events.contains(PollFlags::IN) {
    events | hang_up | PollFlags::RDHUP
  } else {
    events | hang_up
  }
}

/// What a receive finds at a file that is no stream: an error, or nothing, for
/// which it waits.
fn no_stream(kind: &Kind) -> Option<Errno> {
  match kind {
    Kind::Connecting => None,
    Kind::Unconnected => Some(Errno::NOTCONN),
    Kind::Counter(_) | Kind::Ring => Some(Errno::NOTSOCK),
    Kind::Stream { .. } | Kind::Listener { .. } => panic!("this receive is not simulated"),
  }
}

/// Connects the socket `file`, which has asked for it, to the listener at `to`.
/// Returns the result, or nothing if the listener has no room.
fn connect(files: &mut Files, file: usize, to: SocketAddr) -> Option<i32> {
  let Some(listener) = files.listener(to) else {
    files.all[file].kind = Kind::Unconnected;
    files.changed.push(file);
    return Some(-Errno::CONNREFUSED.raw_os_error());
  };
  if !files.takes_one_more(listener) {
    return None;
  }
  let far = files.all.len();
  files.all[file].kind = Kind::stream(far, true);
  // The listener holds it.
  files.all.push(File {
    kind: Kind::stream(file, true),
    holders: 1,
  });
  let mut from = 2_u16.to_ne_bytes().to_vec();
  from.extend((40_000 + file as u16).to_be_bytes());
  from.extend([127, 0, 0, 1]);
  from.resize(16, 0);
  if let Kind::Listener { waiting, .. } = &mut files.all[listener].kind {
    waiting.push_back((far, from));
  }
  files.changed.extend([listener, file]);
  Some(0)
}

/// Copies the `len` bytes at `from`.
///
/// # Safety
///
/// So many bytes can be read there, and nobody writes to them.
unsafe fn copy(from: *const u8, len: usize) -> Vec<u8> {
  (0..len)
    .map(|index| {
      // SAFETY: the caller's.
      let place = unsafe { from.add(index) };
      // SAFETY: the caller's.
      unsafe { place.read() }
    })
    .collect()
}

/// Tries one of the operations that need no choice.
fn attempt(files: &mut Files, request: &Request) -> Option<i32> {
  let (into, len) = match request.wanted {
    Wanted::Ready(events) => {
      let ready = files.ready(request.file) & events;
      return (!ready.is_empty()).then(|| i32::from(ready.bits()));
    }
    Wanted::Buffers { .. } | Wanted::Space { .. } | Wanted::Peer { .. } => {
      unreachable!("it has a way of its own")
    }
    Wanted::Connection { address, len } => {
      let waiting = match &mut files.all[request.file].kind {
        Kind::Listener { waiting, .. } => waiting,
        Kind::Stream { .. } | Kind::Unconnected | Kind::Connecting => {
          return Some(-Errno::INVAL.raw_os_error());
        }
        Kind::Counter(_) | Kind::Ring => return Some(-Errno::NOTSOCK.raw_os_error()),
      };
      let (near, peer) = waiting.pop_front()?;
      // SAFETY: the entry names a length that can be read and written until this
      // completion.
      let room = unsafe { len.read() } as usize;
      let whole = peer.len() as u32;
      // SAFETY: the length says that there is room for so many bytes.
      unsafe { fill(address, peer.into_iter().take(room)) };
      // SAFETY: as above. It is the length of the whole address.
      unsafe { len.write(whole) };
      return Some(files.describe(near));
    }
    Wanted::Bytes { into, len, .. } => (into, len),
  };
  let kind = &mut files.all[request.file].kind;
  let Kind::Stream { inbox, gone, .. } = kind else {
    return no_stream(kind).map(|errno| -errno.raw_os_error());
  };
  if inbox.is_empty() {
    let end = Gone::read(gone.as_mut()?);
    return Some(end.unwrap_or_else(|errno| -errno.raw_os_error()));
  }
  let count = len.min(inbox.len());
  // SAFETY: the entry named `len` bytes, and lets the kernel write there until
  // this completion.
  unsafe { fill(into, inbox.drain(..count)) };
  Some(count as i32)
}

/// The fields of an entry, each one as the plain number that the kernel sees.
#[derive(Clone, Copy, Debug)]
struct Fields {
  priority: u16,
  offset: u64,
  /// The offset, where it is a second address.
  second: *mut u8,
  address: u64,
  pointer: *mut u8,
  len: u32,
  flags: u32,
  buffer: u16,
  file: u32,
}

impl Fields {
  fn of(entry: &io_uring_sqe) -> Self {
    // SAFETY, for each of the reads below: every union of an entry holds plain
    // numbers and pointers, for which every bit pattern of an entry that was
    // written whole is a valid value.
    Self {
      // SAFETY: see above.
      priority: unsafe { entry.ioprio.ioprio },
      // SAFETY: see above.
      offset: unsafe { entry.off_or_addr2.off },
      // SAFETY: see above.
      second: unsafe { entry.off_or_addr2.addr2 }.ptr.cast(),
      // SAFETY: see above.
      address: unsafe { entry.addr_or_splice_off_in.splice_off_in },
      // SAFETY: see above.
      pointer: unsafe { entry.addr_or_splice_off_in.addr }.ptr.cast(),
      // SAFETY: see above.
      len: unsafe { entry.len.len },
      // SAFETY: see above.
      flags: unsafe { entry.op_flags.poll32_events },
      // SAFETY: see above.
      buffer: unsafe { entry.buf.buf_index },
      // SAFETY: see above.
      file: unsafe { entry.splice_fd_in_or_file_index_or_addr_len.file_index },
    }
  }

  /// The real kernel ignores these fields for this operation. A value in one is
  /// left over from the entry that lay there before.
  fn nothing_left_over(&self, ignored: &[&str]) {
    for &name in ignored {
      let value = match name {
        "offset" => self.offset,
        "address" => self.address,
        "len" => u64::from(self.len),
        "flags" => u64::from(self.flags),
        "buffer" => u64::from(self.buffer),
        "file" => u64::from(self.file),
        "priority" => u64::from(self.priority),
        other => unreachable!("no field is called {other}"),
      };
      assert_eq!(value, 0, "the field {name} is left over: {self:?}");
    }
  }
}
