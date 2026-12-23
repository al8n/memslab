//! What the ring believes about the kernel, held against the kernel.
//!
//! Each script drives an instance through a few steps, and writes down
//! everything that it can see: what each call returned, which completions came,
//! and which flags were up. It runs over the simulated kernel and over the real
//! one, and both have to give the same trace. So the simulated kernel, on which
//! every other test rests, cannot be more generous than the real one, and a
//! release of Linux that behaves in another way is found here.
//!
//! CI runs the scripts on the head of every longterm branch that is maintained,
//! in a virtual machine. Under Miri and MemorySanitizer, which cannot follow a
//! real kernel, they only run over the simulated one, as each of its releases.
//!
//! The order in which different operations complete is not promised by anybody.
//! So a trace holds the completions that one look at the queue found sorted by
//! their numbers.

use core::{fmt::Write as _, time::Duration};
use std::{io::Write as _, sync::Arc, thread::JoinHandle};

use rustix::{
  event::PollFlags,
  io::Errno,
  io_uring::{
    IoringCqeFlags, IoringEnterFlags, IoringOp, IoringRecvFlags, IoringSqFlags,
    addr_or_splice_off_in_union, io_uring_ptr, io_uring_sqe, io_uring_user_data, ioprio_union,
    len_union, off_or_addr2_union,
  },
};

use crate::{
  entry,
  instance::{Instance, Sizes},
  kernel::{
    Kernel,
    linux::Linux,
    sim::{Release, Sim, SimFd},
  },
};

/// What a script needs from the world around its ring.
trait World: Kernel {
  /// The release that this kernel is, or behaves as.
  fn release(&self) -> Release;

  /// A new counter at zero: ready to be read once somebody has added to it.
  fn counter(&self) -> Self::Fd;
  /// Adds one to a counter.
  fn signal(&self, counter: &Self::Fd);
  /// Adds one to a counter while the ring waits. What it returns is dropped
  /// after the wait.
  fn signal_soon(&self, counter: &Arc<Self::Fd>) -> Soon;
  /// Takes what a counter holds, or nothing at zero.
  fn take(&self, counter: &Self::Fd) -> Option<u64>;

  /// Both ends of a new stream.
  fn stream(&self) -> (Self::Fd, Self::Fd);
  fn send(&self, end: &Self::Fd, bytes: &[u8]);
  /// Whether the other end is gone, and nothing is left to read. Waits for it
  /// for a while if it is not.
  fn ends(&self, end: &Self::Fd) -> bool;
  /// Whether the other end is still there now.
  fn goes_on(&self, end: &Self::Fd) -> bool;
}

/// The thread that a [`World::signal_soon`] needs, joined when this is dropped.
struct Soon(Option<JoinHandle<()>>);

impl Drop for Soon {
  fn drop(&mut self) {
    if let Some(thread) = self.0.take() {
      thread.join().unwrap();
    }
  }
}

impl World for Sim {
  fn release(&self) -> Release {
    Sim::release(self)
  }

  fn counter(&self) -> SimFd {
    Sim::counter(self)
  }

  fn signal(&self, counter: &SimFd) {
    Sim::signal(self, counter);
  }

  fn signal_soon(&self, counter: &Arc<SimFd>) -> Soon {
    Sim::signal_soon(self, counter);
    Soon(None)
  }

  fn take(&self, counter: &SimFd) -> Option<u64> {
    Sim::take(self, counter)
  }

  fn stream(&self) -> (SimFd, SimFd) {
    Sim::stream(self)
  }

  fn send(&self, end: &SimFd, bytes: &[u8]) {
    Sim::send(self, end, bytes);
  }

  fn ends(&self, end: &SimFd) -> bool {
    self.at_end(end)
  }

  fn goes_on(&self, end: &SimFd) -> bool {
    !self.at_end(end)
  }
}

mod real {
  use std::{
    os::fd::OwnedFd,
    sync::Arc,
    thread,
    time::{Duration, Instant},
  };

  use rustix::{
    event::{EventfdFlags, eventfd},
    io::{Errno, read, write},
    net::{AddressFamily, SocketFlags, SocketType, socketpair},
    system::uname,
  };

  use super::{Linux, Release, Soon, World};

  /// How long the other side takes: long enough for the ring to be waiting.
  const SOON: Duration = Duration::from_millis(50);
  /// How long the kernel may take for what it does in the background.
  const PATIENCE: Duration = Duration::from_secs(20);

  impl World for Linux {
    fn release(&self) -> Release {
      let system = uname();
      let release = system.release().to_str().unwrap();
      let mut numbers = release
        .split(|c: char| !c.is_ascii_digit())
        .map(|number| number.parse().unwrap());
      Release::of(numbers.next().unwrap(), numbers.next().unwrap())
    }

    fn counter(&self) -> OwnedFd {
      eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK).unwrap()
    }

    fn signal(&self, counter: &OwnedFd) {
      assert_eq!(write(counter, &1_u64.to_ne_bytes()), Ok(8));
    }

    fn signal_soon(&self, counter: &Arc<OwnedFd>) -> Soon {
      let counter = Arc::clone(counter);
      Soon(Some(thread::spawn(move || {
        thread::sleep(SOON);
        Linux.signal(&counter);
      })))
    }

    fn take(&self, counter: &OwnedFd) -> Option<u64> {
      let mut count = [0; 8];
      match read(counter, &mut count) {
        Ok(8) => Some(u64::from_ne_bytes(count)),
        Err(Errno::AGAIN) => None,
        other => panic!("not what a counter answers: {other:?}"),
      }
    }

    fn stream(&self) -> (OwnedFd, OwnedFd) {
      let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
      socketpair(AddressFamily::UNIX, SocketType::STREAM, flags, None).unwrap()
    }

    fn send(&self, end: &OwnedFd, bytes: &[u8]) {
      assert_eq!(write(end, bytes), Ok(bytes.len()));
    }

    fn ends(&self, end: &OwnedFd) -> bool {
      let start = Instant::now();
      while self.goes_on(end) {
        if start.elapsed() > PATIENCE {
          return false;
        }
        thread::sleep(Duration::from_millis(5));
      }
      true
    }

    fn goes_on(&self, end: &OwnedFd) -> bool {
      match read(end, &mut [0; 1]) {
        Ok(0) => false,
        Err(Errno::AGAIN) => true,
        other => panic!("not what an empty stream answers: {other:?}"),
      }
    }
  }
}

/// An instance under a script, and what the script has seen.
struct Rig<W: World> {
  world: W,
  /// `None` once the script has ended it.
  ring: Option<Instance<W>>,
  trace: Vec<String>,
}

/// The entries in each queue of a [`Rig`].
const SIZES: Sizes = Sizes {
  submissions: 8,
  completions: 64,
};

/// Waits for one completion at the most so long. It has to be more than the
/// real kernel needs, and it is waited for in full only where nothing comes.
const BRIEFLY: Duration = Duration::from_millis(20);

impl<W: World> Rig<W> {
  fn note(&mut self, line: impl Into<String>) {
    self.trace.push(line.into());
  }

  fn ring(&mut self) -> &mut Instance<W> {
    self.ring.as_mut().unwrap()
  }

  fn push(&mut self, entry: io_uring_sqe) {
    assert!(self.ring().submissions().push(entry), "the queue is full");
  }

  /// Submits what was pushed, runs what was deferred, and waits.
  fn enter(&mut self, at_least: u32, within: Option<Duration>) {
    self.call(at_least, IoringEnterFlags::GETEVENTS, within);
  }

  /// Submits what was pushed, and runs what was deferred.
  fn turn(&mut self) {
    self.enter(0, None);
  }

  /// Submits what was pushed, and nothing else.
  fn submit(&mut self) {
    self.call(0, IoringEnterFlags::empty(), None);
  }

  fn call(&mut self, at_least: u32, flags: IoringEnterFlags, within: Option<Duration>) {
    // SAFETY: every script keeps the memory that its entries name, and has no
    // reference to it, until it has seen their last completions, or for good.
    let answer = unsafe { self.ring().enter(at_least, flags, within) };
    match answer {
      Ok(taken) => self.note(format!("enter: took {taken}")),
      Err(errno) => self.note(format!("enter: {}", name(errno))),
    }
    self.flags();
  }

  /// Notes the flags that are up.
  fn flags(&mut self) {
    let flags = self.ring().submissions().flags();
    let known = IoringSqFlags::TASKRUN | IoringSqFlags::CQ_OVERFLOW;
    assert!(known.contains(flags), "an unknown flag: {flags:?}");
    self.note(format!("flags: {flags:?}"));
  }

  /// Reads every completion that is there, and gives the places back.
  fn reap(&mut self) {
    let mut completions = Vec::new();
    while let Some(completion) = self.ring().completions().pop() {
      completions.push(completion);
    }
    self.ring().completions().publish();
    completions.sort_by_key(|completion| (completion.user_data(), completion.result()));
    let mut line = String::from("completions:");
    for completion in &completions {
      let result = match completion.outcome() {
        Ok(result) => format!("{result:#x}"),
        Err(errno) => name(errno),
      };
      let _ = write!(line, " {}={result}", completion.user_data());
      // Some kernels say whether the socket holds more, and some do not.
      let flags = completion.flags().difference(IoringCqeFlags::SOCK_NONEMPTY);
      assert!(
        flags.is_empty(),
        "a flag that nothing here asked for: {flags:?}"
      );
    }
    self.note(line);
    assert_eq!(self.ring().completions().lost(), 0, "a completion is lost");
  }

  /// Reads every completion that is there. Only how many there are is noted,
  /// where the kernel is free to choose which.
  fn count(&mut self) {
    let mut count = 0;
    while self.ring().completions().pop().is_some() {
      count += 1;
    }
    self.ring().completions().publish();
    self.note(format!("completions: {count} of them"));
  }
}

/// The name of an error, for a trace.
fn name(errno: Errno) -> String {
  let names = [
    (Errno::INVAL, "INVAL"),
    (Errno::BADF, "BADF"),
    (Errno::NOENT, "NOENT"),
    (Errno::CANCELED, "CANCELED"),
    (Errno::TIME, "TIME"),
  ];
  match names.iter().find(|(known, _)| *known == errno) {
    Some((_, name)) => (*name).to_owned(),
    None => format!("{errno:?}"),
  }
}

/// Runs `script` over `world`. Returns what it saw.
fn run<W: World>(world: W, sizes: Sizes, script: fn(&mut Rig<W>)) -> Vec<String> {
  let ring = Instance::new(world.clone(), sizes).unwrap();
  let mut rig = Rig {
    world,
    ring: Some(ring),
    trace: Vec::new(),
  };
  script(&mut rig);
  rig.trace
}

/// Holds the trace of a script over the simulated kernel against its trace over
/// the real one.
fn compare(name: &str, sizes: Sizes, simulated: fn(&mut Rig<Sim>), real: fn(&mut Rig<Linux>)) {
  if cfg!(any(miri, memslab_msan)) {
    for release in Release::ALL {
      run(Sim::new(release), sizes, simulated);
    }
    return;
  }
  let release = Linux.release();
  let expected = run(Sim::new(release), sizes, simulated);
  let found = run(Linux, sizes, real);
  let mut report = format!("script {name}, as {release:?}\n");
  for line in 0..expected.len().max(found.len()) {
    let [simulated, real] =
      [&expected, &found].map(|trace| trace.get(line).map_or("", String::as_str));
    let mark = if simulated == real { ' ' } else { '!' };
    let _ = writeln!(report, "{mark} {line:3}  {simulated:60} | {real}");
  }
  // Past the harness, which would keep it to itself where all is well.
  let _ = std::io::stderr().write_all(report.as_bytes());
  assert!(expected == found, "the two kernels differ:\n{report}");
}

/// Declares the scripts, each with the sizes of its ring.
macro_rules! scripts {
  ($($(#[$meta:meta])* fn $name:ident($rig:ident, $sizes:expr) $body:block)*) => {
    $(
      $(#[$meta])*
      #[test]
      fn $name() {
        fn script<W: World>($rig: &mut Rig<W>) $body
        compare(stringify!($name), $sizes, script::<Sim>, script::<Linux>);
      }
    )*
  };
}

/// Reads into `into`, once.
fn receive(fd: i32, into: &mut Box<[u8; 8]>, wait_first: bool, user_data: u64) -> io_uring_sqe {
  let flags = if wait_first {
    IoringRecvFlags::POLL_FIRST
  } else {
    IoringRecvFlags::empty()
  };
  io_uring_sqe {
    opcode: IoringOp::Recv,
    fd,
    ioprio: ioprio_union { recv_flags: flags },
    addr_or_splice_off_in: addr_or_splice_off_in_union {
      addr: io_uring_ptr::new(into.as_mut_ptr().cast()),
    },
    len: len_union { len: 8 },
    user_data: io_uring_user_data::from_u64(user_data),
    ..io_uring_sqe::default()
  }
}

scripts! {
  /// Many laps of both queues: each entry completes once, with 0 and no flag.
  fn nop(rig, SIZES) {
    rig.turn();
    rig.reap();
    let mut number = 0;
    for count in [1, 8, 3, 8, 8, 8, 8, 5, 8, 8, 8, 8, 8, 2, 8, 8] {
      for _ in 0..count {
        number += 1;
        rig.push(entry::nop(number));
      }
      rig.enter(count, None);
      rig.reap();
    }
  }

  /// The kernel takes the entries at once, and completes them without a call
  /// that waits.
  fn submit_alone(rig, SIZES) {
    for number in 1..=8 {
      rig.push(entry::nop(number));
    }
    let ninth = rig.ring().submissions().push(entry::nop(9));
    rig.submit();
    let room = rig.ring().submissions().room();
    rig.note(format!("a ninth place: {ninth}, then {room} places"));
    rig.reap();
  }

  /// An entry that the kernel refuses completes with an error, and does not
  /// hold up the ones behind it.
  fn refused_entries(rig, SIZES) {
    let counter = rig.world.counter();
    let fd = rig.world.number(&counter);
    rig.push(entry::nop(1));
    rig.push(io_uring_sqe {
      ioprio: ioprio_union { ioprio: 1 },
      ..entry::nop(2)
    });
    rig.push(io_uring_sqe {
      off_or_addr2: off_or_addr2_union { off: 1 },
      ..entry::poll(fd, PollFlags::IN, 3)
    });
    rig.push(entry::poll(1_000_000, PollFlags::IN, 4));
    rig.push(entry::poll(-1, PollFlags::IN, 5));
    rig.push(io_uring_sqe {
      off_or_addr2: off_or_addr2_union { off: 1 },
      ..entry::cancel(3, 6)
    });
    rig.push(entry::nop(7));
    rig.enter(7, None);
    rig.reap();
  }

  /// A poll completes once: at once if the file is ready, and otherwise in the
  /// ring's next call after it is. Until then a flag says that there is work.
  fn poll(rig, SIZES) {
    let ready = rig.world.counter();
    rig.world.signal(&ready);
    let idle = rig.world.counter();
    let numbers = [&ready, &idle].map(|fd| rig.world.number(fd));
    rig.push(entry::poll(numbers[0], PollFlags::IN, 1));
    rig.push(entry::poll(numbers[1], PollFlags::IN, 2));
    rig.turn();
    rig.reap();
    rig.world.signal(&idle);
    rig.flags();
    rig.reap();
    rig.turn();
    rig.reap();
    // It was a single poll: another signal finds nobody.
    rig.world.signal(&idle);
    rig.turn();
    rig.reap();
    let taken = [&ready, &idle].map(|fd| rig.world.take(fd));
    rig.note(format!("taken: {taken:?}"));
  }

  /// A cancel has a completion of its own, and its target ends with one that
  /// says so. A target that is over, or never was, is not found.
  fn cancel(rig, SIZES) {
    let counter = rig.world.counter();
    let fd = rig.world.number(&counter);
    rig.push(entry::poll(fd, PollFlags::IN, 1));
    rig.turn();
    rig.reap();
    rig.push(entry::cancel(1, 2));
    rig.push(entry::cancel(77, 3));
    rig.enter(3, None);
    rig.reap();
    rig.push(entry::cancel(1, 4));
    rig.enter(1, None);
    rig.reap();
    // The target ends in the next call that runs what is deferred.
    rig.push(entry::poll(fd, PollFlags::IN, 5));
    rig.turn();
    rig.push(entry::cancel(5, 6));
    rig.submit();
    rig.reap();
    rig.turn();
    rig.reap();
  }

  /// A cancel in front of its target finds nothing, and the target goes on. One
  /// behind it ends it.
  fn cancel_in_one_batch(rig, SIZES) {
    let counter = rig.world.counter();
    let fd = rig.world.number(&counter);
    rig.push(entry::cancel(2, 1));
    rig.push(entry::poll(fd, PollFlags::IN, 2));
    rig.push(entry::poll(fd, PollFlags::IN, 3));
    rig.push(entry::cancel(3, 4));
    rig.turn();
    rig.reap();
    rig.world.signal(&counter);
    rig.turn();
    rig.reap();
  }

  /// A cancel wins over an event that has happened, as long as the target has
  /// not completed.
  fn cancel_of_a_woken_poll(rig, SIZES) {
    let counter = rig.world.counter();
    let fd = rig.world.number(&counter);
    rig.push(entry::poll(fd, PollFlags::IN, 1));
    rig.turn();
    rig.world.signal(&counter);
    rig.flags();
    rig.push(entry::cancel(1, 2));
    rig.turn();
    rig.reap();
  }

  /// **A cancel that finds nothing does not say that its target is over.**
  ///
  /// Two operations wait for one byte. Both find it there while they settle down
  /// to wait, so both are to be tried again in the ring's next call, and until
  /// then no cancel finds them. One gets the byte. The other waits for the next
  /// one, though it was cancelled.
  fn cancel_misses_what_is_tried_again(rig, SIZES) {
    let (near, far) = rig.world.stream();
    let fd = rig.world.number(&near);
    rig.world.send(&far, b"x");
    let mut bytes = [(); 2].map(|()| Box::new([0_u8; 8]));
    rig.push(receive(fd, &mut bytes[0], true, 1));
    rig.push(receive(fd, &mut bytes[1], true, 1));
    rig.push(entry::cancel(1, 2));
    rig.turn();
    rig.reap();
    // The one that is left waits, and is found now.
    rig.turn();
    rig.reap();
    rig.push(entry::cancel(1, 3));
    rig.turn();
    rig.reap();
    let got: u8 = bytes.iter().map(|bytes| bytes[0]).sum();
    rig.note(format!("got: {got}"));
  }

  /// One entry cancels everything, and says how much that was.
  fn cancel_everything(rig, SIZES) {
    let counters = [(); 5].map(|()| rig.world.counter());
    for (number, counter) in (1..).zip(&counters) {
      let fd = rig.world.number(counter);
      rig.push(entry::poll(fd, PollFlags::IN, number));
    }
    rig.turn();
    rig.reap();
    rig.push(entry::cancel_all(9));
    rig.turn();
    rig.reap();
    rig.push(entry::cancel_all(10));
    rig.turn();
    rig.reap();
  }

  /// A signal from another thread ends a wait. The counter is ready until
  /// somebody takes what it holds.
  fn wake(rig, SIZES) {
    let counter = Arc::new(rig.world.counter());
    let fd = rig.world.number(&counter);
    for (number, within) in [(1, None), (2, Some(Duration::MAX)), (3, Some(Duration::from_secs(60)))] {
      rig.push(entry::poll(fd, PollFlags::IN, number));
      let soon = rig.world.signal_soon(&counter);
      rig.enter(1, within);
      drop(soon);
      rig.reap();
      let taken = rig.world.take(&counter);
      rig.note(format!("taken: {taken:?}"));
    }
    rig.world.signal(&counter);
    rig.push(entry::poll(fd, PollFlags::IN, 4));
    rig.push(entry::poll(fd, PollFlags::IN, 5));
    rig.enter(2, None);
    rig.reap();
  }

  /// A wait ends when its time is up. That is an error only if there is nothing
  /// to report: neither an entry taken, nor a completion.
  fn wait_in_vain(rig, SIZES) {
    rig.enter(1, Some(BRIEFLY));
    let counter = rig.world.counter();
    let fd = rig.world.number(&counter);
    rig.push(entry::poll(fd, PollFlags::IN, 1));
    rig.enter(1, Some(BRIEFLY));
    rig.push(entry::nop(2));
    rig.enter(2, Some(BRIEFLY));
    rig.enter(2, Some(BRIEFLY));
    rig.reap();
    rig.enter(1, Some(BRIEFLY));
    rig.enter(0, Some(BRIEFLY));
    rig.reap();
  }

  /// What is waiting to be read counts for a wait.
  fn unread_completions_end_a_wait(rig, SIZES) {
    for number in 1..=3 {
      rig.push(entry::nop(number));
    }
    rig.submit();
    rig.enter(3, None);
    rig.enter(1, None);
    rig.reap();
    rig.enter(1, Some(BRIEFLY));
  }

  /// How many deferred items one call runs, and how the flag tells that some
  /// are left.
  fn many_deferred_items(rig, Sizes { submissions: 128, completions: 256 }) {
    let counter = rig.world.counter();
    let fd = rig.world.number(&counter);
    for wait in [0, 30] {
      for number in 1..=100 {
        rig.push(entry::poll(fd, PollFlags::IN, number));
      }
      rig.turn();
      rig.reap();
      rig.world.signal(&counter);
      rig.flags();
      // A wait for more than the limit runs more.
      rig.enter(wait, None);
      rig.count();
      // An entry that is submitted has a pass of its own, before the wait's.
      rig.push(entry::nop(101));
      rig.turn();
      rig.count();
      for _ in 0..5 {
        rig.turn();
        rig.count();
      }
      rig.world.take(&counter);
    }
  }

  /// Completions that do not fit are kept, and a flag says so. They come once
  /// there is room and the ring asks.
  fn completions_beyond_the_queue(rig, Sizes { submissions: 4, completions: 4 }) {
    for number in 1..=10 {
      rig.push(entry::nop(number));
      rig.submit();
    }
    rig.reap();
    rig.flags();
    rig.reap();
    rig.turn();
    rig.reap();
    rig.turn();
    rig.reap();
    rig.turn();
    rig.reap();
  }

  /// A descriptor that is closed does not end the operation that waits for its
  /// file, and the file stays open until the operation has ended.
  fn close_under_a_poll(rig, SIZES) {
    let (near, far) = rig.world.stream();
    let fd = rig.world.number(&near);
    rig.push(entry::poll(fd, PollFlags::IN, 1));
    rig.turn();
    drop(near);
    rig.turn();
    rig.reap();
    let goes_on = rig.world.goes_on(&far);
    rig.note(format!("the far end goes on: {goes_on}"));
    rig.push(entry::cancel(1, 2));
    rig.turn();
    rig.reap();
    let ends = rig.world.ends(&far);
    rig.note(format!("the far end sees the end: {ends}"));
  }

  /// A connection that is closed while another operation waits for ever is
  /// closed for its peer too.
  fn close_beside_a_poll(rig, SIZES) {
    let idle = rig.world.counter();
    let idle_fd = rig.world.number(&idle);
    rig.push(entry::poll(idle_fd, PollFlags::IN, 1));
    rig.turn();
    let (near, far) = rig.world.stream();
    let fd = rig.world.number(&near);
    rig.push(entry::poll(fd, PollFlags::IN, 2));
    rig.turn();
    rig.reap();
    rig.world.send(&far, b"x");
    rig.turn();
    rig.reap();
    let mut byte = Box::new([0_u8; 8]);
    rig.push(receive(fd, &mut byte, false, 3));
    rig.enter(1, None);
    rig.reap();
    rig.note(format!("got: {byte:?}"));
    drop(near);
    let ends = rig.world.ends(&far);
    rig.note(format!("the far end sees the end: {ends}"));
  }

  /// A peer that goes away wakes a poll, and a read then finds the end.
  fn a_peer_that_goes_away(rig, SIZES) {
    let (near, far) = rig.world.stream();
    let fd = rig.world.number(&near);
    rig.push(entry::poll(fd, PollFlags::IN, 1));
    rig.turn();
    rig.reap();
    drop(far);
    rig.turn();
    rig.reap();
    let mut bytes = Box::new([0_u8; 8]);
    rig.push(receive(fd, &mut bytes, false, 2));
    rig.enter(1, None);
    rig.reap();
  }

  /// When the ring goes, the operations in flight go, and the files that they
  /// held.
  fn the_ring_goes_first(rig, SIZES) {
    let (near, far) = rig.world.stream();
    let fd = rig.world.number(&near);
    rig.push(entry::poll(fd, PollFlags::IN, 1));
    rig.turn();
    drop(near);
    let goes_on = rig.world.goes_on(&far);
    rig.note(format!("the far end goes on: {goes_on}"));
    rig.ring = None;
    let ends = rig.world.ends(&far);
    rig.note(format!("the far end sees the end: {ends}"));
  }
}
