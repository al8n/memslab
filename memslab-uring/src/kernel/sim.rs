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
//! - Four operations: `NOP`, `POLL_ADD`, `ASYNC_CANCEL` and a single `RECV`.
//! - Two kinds of file: a counter, as `eventfd(2)` makes, and one end of a
//!   stream. A file lives while a descriptor or a request holds it.
//! - Time passes only while a call waits.
//!
//! A wait that nothing would ever end is a panic here, because a real one would
//! hang.
//!
//! # What it chooses
//!
//! By itself it does what the real kernel does when nothing is in its way. A
//! test can give it [choices](Sim::choose): then it takes entries in part,
//! finishes operations in another order, lets a wait end early, or tries an
//! operation again when a cancel looks for it.

use core::{
  alloc::Layout,
  cell::RefCell,
  ffi::c_void,
  ptr::NonNull,
  sync::atomic::{AtomicU32, Ordering},
  time::Duration,
};
use std::{
  alloc::{alloc_zeroed, dealloc, handle_alloc_error},
  collections::{BTreeMap, VecDeque},
  os::fd::RawFd,
  rc::Rc,
  thread::{self, ThreadId},
};

use rustix::{
  event::PollFlags,
  io::Errno,
  io_uring::{
    IoringAsyncCancelFlags, IoringCqeFlags, IoringEnterFlags, IoringFeatureFlags, IoringOp,
    IoringRecvFlags, IoringRegisterOp, IoringSetupFlags, IoringSqFlags, io_uring_params,
    io_uring_sqe,
  },
  thread::CpuSet,
};

use super::{Area, Kernel};
use crate::queue::{Completion, Word};

#[cfg(test)]
pub(crate) mod apart;

/// What tells one release of Linux from another, as far as a ring can see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Release {
  /// The queue of submissions needs no array of places: from 6.6 on.
  no_array: bool,
  /// One call runs at most so many deferred items, or as many as it waits for:
  /// from 6.13 on.
  batch: Option<u32>,
}

impl Release {
  /// Linux 6.1, the oldest that the ring runs on.
  pub(crate) const V6_1: Self = Self {
    no_array: false,
    batch: None,
  };
  /// Linux 6.6, and 6.12, which differs from it in nothing that is known here.
  pub(crate) const V6_6: Self = Self {
    no_array: true,
    batch: None,
  };
  /// Linux 6.18.
  pub(crate) const V6_18: Self = Self {
    no_array: true,
    batch: Some(20),
  };
  /// Every release that differs from the others.
  pub(crate) const ALL: [Self; 3] = [Self::V6_1, Self::V6_6, Self::V6_18];

  /// The release that `major.minor` behaves as.
  pub(crate) fn of(major: u32, minor: u32) -> Self {
    let release = (major, minor);
    if release < (6, 6) {
      Self::V6_1
    } else if release < (6, 13) {
      Self::V6_6
    } else {
      Self::V6_18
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
  /// The requests of an instance that has gone, if they outlive it.
  orphans: Vec<Request>,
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
    let orphans = core::mem::take(&mut self.0.borrow_mut().orphans);
    for request in &orphans {
      if let Wanted::Bytes { into, len, .. } = request.wanted {
        for index in 0..len {
          // SAFETY: `index` is below the length that the entry gave.
          let place = unsafe { into.add(index) };
          // SAFETY: the ring has to keep the memory for as long as the request
          // has not completed, and it never has.
          unsafe { place.write(0xEE) };
        }
      }
    }
    orphans.len()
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

  /// Both ends of a new stream.
  pub(crate) fn stream(&self) -> (SimFd, SimFd) {
    let first = self.0.borrow().files.all.len();
    let end = |peer| Kind::Stream {
      peer,
      inbox: VecDeque::new(),
      ended: false,
    };
    (self.fd(end(first + 1)), self.fd(end(first)))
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

  /// Whether a read from this end of a stream finds that the other one is gone.
  pub(crate) fn at_end(&self, end: &SimFd) -> bool {
    let world = self.0.borrow();
    let id = world.files.find(end.number).expect("an open end");
    matches!(&world.files.all[id].kind,
      Kind::Stream { inbox, ended: true, .. } if inbox.is_empty())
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
}

/// The operations that this kernel has.
const OPERATIONS: [IoringOp; 4] = [
  IoringOp::Nop,
  IoringOp::PollAdd,
  IoringOp::AsyncCancel,
  IoringOp::Recv,
];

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
      let ended = if interrupted {
        Err(Errno::INTR)
      } else if within == Some(Duration::ZERO) {
        Err(Errno::TIME)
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
    /// Whether the other end is gone.
    ended: bool,
  },
  Ring,
}

impl Files {
  fn add(&mut self, kind: Kind) -> RawFd {
    let id = self.all.len();
    self.all.push(File { kind, holders: 1 });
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
  /// other end finds out.
  fn release(&mut self, id: usize) {
    self.all[id].holders -= 1;
    if self.all[id].holders > 0 {
      return;
    }
    if let Kind::Stream { peer, .. } = self.all[id].kind {
      if let Kind::Stream { ended, .. } = &mut self.all[peer].kind {
        *ended = true;
      }
      self.changed.push(peer);
    }
  }

  /// What `poll(2)` would say about a file.
  fn ready(&self, id: usize) -> PollFlags {
    match &self.all[id].kind {
      Kind::Counter(0) => PollFlags::OUT,
      Kind::Counter(_) => PollFlags::IN | PollFlags::OUT,
      Kind::Stream { inbox, ended, .. } => match (inbox.is_empty(), ended) {
        (_, true) => PollFlags::IN | PollFlags::OUT | PollFlags::RDHUP | PollFlags::HUP,
        (false, false) => PollFlags::IN | PollFlags::OUT,
        (true, false) => PollFlags::OUT,
      },
      Kind::Ring => PollFlags::empty(),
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
  /// The requests whose work waits for the ring's next call.
  work: VecDeque<u64>,
  /// The completions that did not fit.
  kept: VecDeque<Completion>,
  /// The completions of the entries of one call.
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
      work: VecDeque::new(),
      kept: VecDeque::new(),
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
    while !self.batch.is_empty() {
      let next = self.choices.of(self.batch.len());
      let completion = self.batch.remove(next);
      self.post(completion);
    }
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
      let names_a_file = matches!(entry.opcode, IoringOp::PollAdd | IoringOp::Recv);
      queued.push((entry.user_data.u64_(), names_a_file.then_some(entry.fd)));
    }
    queued
  }

  /// Starts an operation. Returns its result if it is over at once.
  fn start(&mut self, files: &mut Files, entry: &io_uring_sqe) -> Result<Option<i32>, Errno> {
    let fields = Fields::of(entry);
    if !entry.flags.is_empty() || entry.personality != 0 {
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
    if matches!(
      request.wanted,
      Wanted::Bytes {
        wait_first: true,
        ..
      }
    ) {
      // It waits for its file, and only then tries. If the file is ready while
      // it settles down to wait, the try is work for the ring's next call.
      if files.ready(request.file).contains(PollFlags::IN) {
        request.state = State::Retried;
        self.defer(id);
      }
    } else if let Some(result) = attempt(files, &request) {
      return Some(result);
    } else if matches!(request.wanted, Wanted::Bytes { .. }) && self.choices.rarely() {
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

  /// Wakes the requests whose files have changed.
  fn wake(&mut self, files: &mut Files) {
    for file in core::mem::take(&mut files.changed) {
      let ready = files.ready(file);
      let mut woken = Vec::new();
      for (&id, request) in &mut self.requests {
        if request.file != file {
          continue;
        }
        let events = match request.wanted {
          Wanted::Ready(events) => events,
          Wanted::Bytes { .. } => with_trouble(PollFlags::IN),
        };
        if !ready.intersects(events) {
          continue;
        }
        if request.state == State::Armed {
          request.state = State::Woken(ready & events);
          woken.push(id);
        }
      }
      for id in woken {
        self.defer(id);
      }
    }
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
    for _ in 0..at_most {
      let next = self.choices.of(self.work.len());
      let Some(id) = self.work.remove(next) else {
        break;
      };
      self.finish(files, id);
    }
    if self.work.is_empty() {
      self.lower(IoringSqFlags::TASKRUN);
    }
  }

  /// Runs one item of work.
  fn finish(&mut self, files: &mut Files, id: u64) {
    let request = self.requests[&id];
    let result = match request.state {
      State::Cancelled => Some(Err(Errno::CANCELED)),
      State::Woken(ready) if matches!(request.wanted, Wanted::Ready(_)) => {
        Some(Ok(i32::from(ready.bits())))
      }
      State::Woken(_) | State::Retried => attempt(files, &request).map(Ok),
      State::Armed => unreachable!("an armed request has no work"),
    };
    match result {
      Some(result) => {
        self.requests.remove(&id);
        files.release(request.file);
        self.wake(files);
        self.post(completed(request.user_data, result));
      }
      None => {
        self.requests.get_mut(&id).expect("still there").state = State::Armed;
      }
    }
  }

  /// Posts a completion, or keeps it while the queue is full.
  fn post(&mut self, completion: Completion) {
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

/// `events`, and what a poll reports whether it was asked to or not.
fn with_trouble(events: PollFlags) -> PollFlags {
  let hang_up = PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL;
  if events.contains(PollFlags::IN) {
    events | hang_up | PollFlags::RDHUP
  } else {
    events | hang_up
  }
}

/// Tries an operation. Returns its result, or nothing if it has to wait.
fn attempt(files: &mut Files, request: &Request) -> Option<i32> {
  let (into, len) = match request.wanted {
    Wanted::Ready(events) => {
      let ready = files.ready(request.file) & events;
      return (!ready.is_empty()).then(|| i32::from(ready.bits()));
    }
    Wanted::Bytes { into, len, .. } => (into, len),
  };
  let Kind::Stream { inbox, ended, .. } = &mut files.all[request.file].kind else {
    return Some(-Errno::NOTSOCK.raw_os_error());
  };
  if inbox.is_empty() {
    return ended.then_some(0);
  }
  let count = len.min(inbox.len());
  for (index, byte) in inbox.drain(..count).enumerate() {
    // SAFETY: `index` is below `len`, and the entry named that many bytes.
    let place = unsafe { into.add(index) };
    // SAFETY: the entry lets the kernel write there until this completion.
    unsafe { place.write(byte) };
  }
  Some(count as i32)
}

/// The fields of an entry, each one as the plain number that the kernel sees.
#[derive(Clone, Copy, Debug)]
struct Fields {
  priority: u16,
  offset: u64,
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
        other => unreachable!("no field is called {other}"),
      };
      assert_eq!(value, 0, "the field {name} is left over: {self:?}");
    }
  }
}
