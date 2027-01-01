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

use core::{cell::UnsafeCell, fmt::Write as _, net::SocketAddr, ops::Range, time::Duration};
use std::{
  collections::{BTreeMap, VecDeque},
  io::Write as _,
  net::Shutdown,
  os::fd::RawFd,
  sync::Arc,
  thread::JoinHandle,
};

use memslab::{ClassSpec, LocalSlabPool, PoolConfig, SlabLease};
use rustix::{
  event::PollFlags,
  io::Errno,
  io_uring::{
    IoringCqeFlags, IoringEnterFlags, IoringRecvFlags, IoringSqFlags, io_uring_buf_reg,
    io_uring_sqe, ioprio_union, off_or_addr2_union,
  },
};

use crate::{
  addresses::Addresses,
  buffers::BufferRing,
  config::RingConfig,
  driver::{Driver, Happened},
  entry,
  error::SetupError,
  instance::{Instance, Sizes},
  kernel::{
    Kernel,
    linux::Linux,
    sim::{Release, Sim, SimFd},
  },
  ops::{Key, Work},
  ring::{RxBuf, Wait},
  sends::TxBuf,
};

/// What a script needs from the world around its ring.
trait World: Kernel {
  /// The release that this kernel is, or behaves as.
  fn release(&self) -> Release;

  /// A new counter at zero: ready to be read once somebody has added to it.
  fn new_counter(&self) -> Self::Fd;
  /// Adds one to a counter.
  fn signal(&self, counter: &Self::Fd);
  /// Adds one to a counter while the ring waits. What it returns is dropped
  /// after the wait.
  fn signal_soon(&self, counter: &Arc<Self::Fd>) -> Soon;
  /// Takes what a counter holds, or nothing at zero.
  fn empty(&self, counter: &Self::Fd) -> Option<u64>;

  /// A new pair of Unix sockets.
  fn pair(&self) -> (Self::Fd, Self::Fd);
  /// Both ends of a new TCP connection, on this machine's own network.
  fn connection(&self) -> (Self::Fd, Self::Fd);
  fn send(&self, end: &Self::Fd, bytes: &[u8]);
  /// Sends dots from `end` until there is no room for more.
  fn fill(&self, end: &Self::Fd);
  /// Reads what is there now, up to `most` bytes.
  fn read(&self, end: &Self::Fd, most: usize) -> Vec<u8>;
  /// Closes one end of a TCP connection, and resets it for the other.
  fn reset(&self, end: Self::Fd);
  /// Waits until `end` is ready for `events`, as `poll(2)` does. It reads nothing.
  /// Whatever was sent before that is there then.
  fn wait_until(&self, end: &Self::Fd, events: PollFlags);
  /// Whether the other end is gone, and nothing is left to read. Waits for it
  /// for a while if it is not.
  fn ends(&self, end: &Self::Fd) -> bool;
  /// Whether the other end is still there now.
  fn goes_on(&self, end: &Self::Fd) -> bool;

  /// A new listener for TCP, on this machine's own network.
  fn listener(&self) -> Self::Fd;
  /// A connection to that listener, which waits to be accepted: the peer's end,
  /// and its address.
  fn connect(&self, listener: &Self::Fd) -> (Self::Fd, SocketAddr);
  /// A listener for TCP that has no room for another connection.
  fn full_listener(&self) -> Self::Fd;
  /// Where a listener for TCP listens.
  fn address(&self, listener: &Self::Fd) -> SocketAddr;
  /// Accepts the connection that waits in a listener for TCP.
  fn accept(&self, listener: &Self::Fd) -> Self::Fd;
  /// A TCP socket without a connection.
  fn socket(&self) -> Self::Fd;
  /// A listener for Unix sockets, and a connection that waits there. Its peer has
  /// an address of 103 bytes.
  fn unix_connection(&self) -> (Self::Fd, Self::Fd);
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

  fn new_counter(&self) -> SimFd {
    Sim::new_counter(self)
  }

  fn signal(&self, counter: &SimFd) {
    Sim::signal(self, counter);
  }

  fn signal_soon(&self, counter: &Arc<SimFd>) -> Soon {
    Sim::signal_soon(self, counter);
    Soon(None)
  }

  fn empty(&self, counter: &SimFd) -> Option<u64> {
    Sim::empty(self, counter)
  }

  fn pair(&self) -> (SimFd, SimFd) {
    Sim::pair(self)
  }

  fn connection(&self) -> (SimFd, SimFd) {
    Sim::connection(self)
  }

  fn send(&self, end: &SimFd, bytes: &[u8]) {
    Sim::send(self, end, bytes);
  }

  fn fill(&self, end: &SimFd) {
    Sim::fill(self, end);
  }

  fn read(&self, end: &SimFd, most: usize) -> Vec<u8> {
    Sim::read(self, end, most)
  }

  fn reset(&self, end: SimFd) {
    Sim::reset(self, end);
  }

  fn wait_until(&self, _end: &SimFd, _events: PollFlags) {
    // Everything arrives at once here.
  }

  fn ends(&self, end: &SimFd) -> bool {
    self.at_end(end)
  }

  fn goes_on(&self, end: &SimFd) -> bool {
    !self.at_end(end)
  }

  fn listener(&self) -> SimFd {
    Sim::listener(self, true)
  }

  fn connect(&self, listener: &SimFd) -> (SimFd, SocketAddr) {
    // Port 7 of 127.0.0.1, in the form of a `sockaddr`.
    let family = 2_u16.to_ne_bytes();
    let mut bytes = [&family[..], &[0, 7, 127, 0, 0, 1]].concat();
    bytes.resize(16, 0);
    let address = "127.0.0.1:7".parse().unwrap();
    (Sim::connect(self, listener, &bytes), address)
  }

  fn full_listener(&self) -> SimFd {
    self.listener_for(0, true)
  }

  fn address(&self, listener: &SimFd) -> SocketAddr {
    Sim::address(self, listener)
  }

  fn accept(&self, listener: &SimFd) -> SimFd {
    Sim::accept(self, listener)
  }

  fn socket(&self) -> SimFd {
    Sim::socket(self)
  }

  fn unix_connection(&self) -> (SimFd, SimFd) {
    let listener = Sim::listener(self, false);
    let mut bytes = vec![b'x'; 103];
    bytes[..2].copy_from_slice(&1_u16.to_ne_bytes());
    let peer = Sim::connect(self, &listener, &bytes);
    (listener, peer)
  }
}

mod real {
  use std::{
    net::{SocketAddr, TcpListener, TcpStream},
    os::fd::OwnedFd,
    process,
    sync::{
      Arc,
      atomic::{AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
  };

  use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::{Errno, read, write},
    net::{
      AddressFamily, SocketAddrUnix, SocketFlags, SocketType, bind, connect, listen, socket_with,
      socketpair, sockopt::set_socket_linger,
    },
    system::uname,
  };

  use super::{Kernel, Linux, Release, Soon, World};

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

    fn new_counter(&self) -> OwnedFd {
      self.counter().unwrap()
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

    fn empty(&self, counter: &OwnedFd) -> Option<u64> {
      match self.take(counter) {
        Ok(count) => Some(count),
        Err(Errno::AGAIN) => None,
        other => panic!("not what a counter answers: {other:?}"),
      }
    }

    fn pair(&self) -> (OwnedFd, OwnedFd) {
      let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
      socketpair(AddressFamily::UNIX, SocketType::STREAM, flags, None).unwrap()
    }

    fn connection(&self) -> (OwnedFd, OwnedFd) {
      let listener = self.listener();
      let (far, _) = self.connect(&listener);
      let (near, _) = TcpListener::from(listener).accept().unwrap();
      (near.into(), far)
    }

    fn send(&self, end: &OwnedFd, bytes: &[u8]) {
      assert_eq!(write(end, bytes), Ok(bytes.len()));
    }

    fn fill(&self, end: &OwnedFd) {
      loop {
        match write(end, &[b'.'; 1024]) {
          Ok(_) => {}
          Err(Errno::AGAIN) => return,
          Err(other) => panic!("not what a stream answers: {other:?}"),
        }
      }
    }

    fn read(&self, end: &OwnedFd, most: usize) -> Vec<u8> {
      let (mut bytes, mut some) = (Vec::new(), [0; 4096]);
      while bytes.len() < most {
        let room = some.len().min(most - bytes.len());
        match read(end, &mut some[..room]) {
          Ok(0) | Err(Errno::AGAIN) => break,
          Ok(count) => bytes.extend(&some[..count]),
          Err(other) => panic!("not what a stream answers: {other:?}"),
        }
      }
      bytes
    }

    fn reset(&self, end: OwnedFd) {
      set_socket_linger(&end, Some(Duration::ZERO)).unwrap();
    }

    fn wait_until(&self, end: &OwnedFd, events: PollFlags) {
      let mut ends = [PollFd::new(end, events)];
      let patience = Timespec::try_from(PATIENCE).unwrap();
      assert_eq!(poll(&mut ends, Some(&patience)), Ok(1), "nothing comes");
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

    fn listener(&self) -> OwnedFd {
      TcpListener::bind("127.0.0.1:0").unwrap().into()
    }

    fn connect(&self, listener: &OwnedFd) -> (OwnedFd, SocketAddr) {
      let listener = TcpListener::from(listener.try_clone().unwrap());
      let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
      peer.set_nonblocking(true).unwrap();
      let address = peer.local_addr().unwrap();
      (peer.into(), address)
    }

    fn full_listener(&self) -> OwnedFd {
      let listener = self.socket();
      bind(&listener, &SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
      // It has room for two, which stay there when their peers close.
      listen(&listener, 1).unwrap();
      for _ in 0..2 {
        drop(self.connect(&listener));
      }
      listener
    }

    fn address(&self, listener: &OwnedFd) -> SocketAddr {
      let listener = TcpListener::from(listener.try_clone().unwrap());
      listener.local_addr().unwrap()
    }

    fn accept(&self, listener: &OwnedFd) -> OwnedFd {
      let listener = TcpListener::from(listener.try_clone().unwrap());
      let (end, _) = listener.accept().unwrap();
      end.set_nonblocking(true).unwrap();
      end.into()
    }

    fn socket(&self) -> OwnedFd {
      let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
      socket_with(AddressFamily::INET, SocketType::STREAM, flags, None).unwrap()
    }

    fn unix_connection(&self) -> (OwnedFd, OwnedFd) {
      let socket = || {
        let flags = SocketFlags::CLOEXEC;
        socket_with(AddressFamily::UNIX, SocketType::STREAM, flags, None).unwrap()
      };
      // Names that no file has, and no other test: 100 bytes behind the family
      // and the zero that stands in front of such a name.
      static NEXT: AtomicU32 = AtomicU32::new(0);
      let name = || {
        let next = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("memslab-uring {} {next} ", process::id());
        SocketAddrUnix::new_abstract_name(format!("{name:-<100}").as_bytes()).unwrap()
      };
      let (listener, address) = (socket(), name());
      bind(&listener, &address).unwrap();
      listen(&listener, 1).unwrap();
      let peer = socket();
      bind(&peer, &name()).unwrap();
      connect(&peer, &address).unwrap();
      (listener, peer)
    }
  }
}

/// A few buffers of 8 bytes, which a script lends by itself.
struct Shelf {
  ring: BufferRing,
  buffers: Vec<UnsafeCell<[u8; 8]>>,
}

impl Shelf {
  /// The first `len` bytes of a buffer that the kernel has filled.
  fn bytes(&self, number: u16, len: u32) -> String {
    // SAFETY: the kernel is done with the buffer. It was initialized.
    let bytes = unsafe { self.buffers[usize::from(number)].get().read() };
    String::from_utf8_lossy(&bytes[..len as usize]).into_owned()
  }
}

/// An instance under a script, and what the script has seen.
struct Rig<W: World> {
  world: W,
  /// `None` once the script has ended it.
  ring: Option<Instance<W>>,
  /// What the kernel may write to. It goes after the instance, and every script
  /// ends whatever writes there before that.
  shelf: Option<Shelf>,
  fields: Addresses,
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
    let submit = self.ring().submissions().waiting();
    // SAFETY: every script keeps the memory that its entries name, and has no
    // reference to it, until it has seen their last completions.
    let answer = unsafe { self.ring().enter(submit, at_least, flags, within) };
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
    // The buffers of one receive come in the order of its bytes.
    completions.sort_by_key(|completion| {
      let result = completion.buffer().is_none().then(|| completion.result());
      (completion.user_data(), result)
    });
    let mut line = String::from("completions:");
    for completion in &completions {
      let result = match (completion.outcome(), completion.buffer()) {
        (Ok(result), None) => format!("{result:#x}"),
        (Ok(len), Some(number)) => {
          let bytes = self.shelf.as_ref().unwrap().bytes(number, len);
          format!("{bytes:?} in {number}")
        }
        (Err(errno), None) => name(errno),
        (Err(errno), Some(number)) => format!("{} with {number}", name(errno)),
      };
      let more = if completion.is_last() {
        ""
      } else {
        " and more"
      };
      let _ = write!(line, " {}={result}{more}", completion.user_data());
      // Some kernels say whether the socket holds more, and some do not. The
      // upper half is the number of the buffer.
      let flags = IoringCqeFlags::from_bits_retain(completion.flags().bits() & 0xFFFF);
      let known = IoringCqeFlags::SOCK_NONEMPTY | IoringCqeFlags::BUFFER | IoringCqeFlags::MORE;
      let flags = flags.difference(known);
      assert!(
        flags.is_empty(),
        "a flag that nothing here asked for: {flags:?}"
      );
    }
    self.note(line);
    assert_eq!(self.ring().completions().lost(), 0, "a completion is lost");
  }

  /// Registers the group 0, with room for `places` buffers. None is lent.
  fn shelve(&mut self, places: u16) {
    let places = places.into();
    let shelf = Shelf {
      ring: BufferRing::new(places, self.world.page_size()).unwrap(),
      buffers: (0..places).map(|_| UnsafeCell::new([0; 8])).collect(),
    };
    let registration = shelf.ring.registration(0);
    self.shelf = Some(shelf);
    self.register(registration);
  }

  fn register(&mut self, buffers: io_uring_buf_reg) {
    // SAFETY: the shelf is there until the instance has gone. Where the memory is
    // not a shelf's, the kernel refuses it.
    let answer = unsafe { self.ring().register_buffers(buffers) };
    self.note(match answer {
      Ok(()) => "register: done".to_owned(),
      Err(SetupError::System(refused)) => {
        let errno = Errno::from_raw_os_error(refused.error().raw_os_error());
        format!("register: {}", name(errno))
      }
      Err(other) => format!("register: {other}"),
    });
  }

  /// Lends the kernel some buffers of the shelf.
  fn lend(&mut self, numbers: Range<u16>) {
    let shelf = self.shelf.as_mut().unwrap();
    for number in numbers {
      let at = shelf.buffers[usize::from(number)].get();
      // SAFETY: nobody reads the buffer before a completion has named it. Every
      // script lends no more than there is room for, and no number twice at a
      // time.
      unsafe { shelf.ring.lend(at.cast(), 8, number) };
    }
  }

  /// Accepts a connection from `listener`. Its address goes to the field `field`.
  fn accept(&mut self, listener: &W::Fd, field: u32, user_data: u64) {
    let fd = self.world.number(listener);
    // SAFETY: no script uses a field again before its accept is over.
    let (address, len) = unsafe { self.fields.ready(field) }.unwrap();
    self.push(entry::accept(fd, address, len, user_data));
  }

  /// Connects `socket` to `to`, an address that goes to the field `field`.
  fn connect(&mut self, socket: &W::Fd, to: SocketAddr, field: u32, user_data: u64) {
    let fd = self.world.number(socket);
    // SAFETY: no script uses a field again.
    unsafe { self.fields.write(field, to) };
    // SAFETY: as above.
    let (address, len) = unsafe { self.fields.written(field) }.unwrap();
    self.push(entry::connect(fd, address, len, user_data));
  }

  /// Reads every completion that is there, each of an accept that has brought a
  /// connection, and returns this side's ends. `field` says which field belongs
  /// to a number. Which accept gets which connection, the kernel chooses.
  fn accepted(&mut self, field: fn(u64) -> u32) -> Vec<(W::Fd, Option<SocketAddr>)> {
    let mut connections = Vec::new();
    while let Some(completion) = self.ring().completions().pop() {
      let number = completion.outcome().unwrap().try_into().unwrap();
      // SAFETY: the accept has just brought this descriptor.
      let fd = unsafe { self.world.own(number) };
      // SAFETY: that was the only completion of the accept that has this field.
      let from = unsafe { self.fields.read(field(completion.user_data())) };
      connections.push((fd, from));
    }
    self.ring().completions().publish();
    self.note(format!("accepted: {}", connections.len()));
    connections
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

/// The entry of a send of `bytes`.
fn send(fd: RawFd, bytes: &[u8], user_data: u64) -> io_uring_sqe {
  entry::send(fd, bytes.as_ptr(), bytes.len() as u32, user_data)
}

/// The name of an error, for a trace.
fn name(errno: Errno) -> String {
  let names = [
    (Errno::INVAL, "INVAL"),
    (Errno::BADF, "BADF"),
    (Errno::NOENT, "NOENT"),
    (Errno::CANCELED, "CANCELED"),
    (Errno::TIME, "TIME"),
    (Errno::NOBUFS, "NOBUFS"),
    (Errno::NOTSOCK, "NOTSOCK"),
    (Errno::EXIST, "EXIST"),
    (Errno::FAULT, "FAULT"),
    (Errno::CONNRESET, "CONNRESET"),
    (Errno::PIPE, "PIPE"),
    (Errno::NOTCONN, "NOTCONN"),
    (Errno::ALREADY, "ALREADY"),
    (Errno::ISCONN, "ISCONN"),
    (Errno::CONNREFUSED, "CONNREFUSED"),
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
    shelf: None,
    fields: Addresses::new(4).unwrap(),
    trace: Vec::new(),
  };
  script(&mut rig);
  rig.trace
}

/// Holds the trace of a script over the simulated kernel against its trace over
/// the real one.
fn compare(name: &str, simulated: fn(Sim) -> Vec<String>, real: fn(Linux) -> Vec<String>) {
  if cfg!(any(miri, memslab_msan)) {
    for release in Release::ALL {
      simulated(Sim::new(release));
    }
    return;
  }
  let release = Linux.release();
  let expected = simulated(Sim::new(release));
  let found = real(Linux);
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

/// Declares the scripts for a bare instance, each with the sizes of its queues.
macro_rules! scripts {
  ($($(#[$meta:meta])* fn $name:ident($rig:ident, $sizes:expr) $body:block)*) => {
    $(
      $(#[$meta])*
      #[test]
      fn $name() {
        fn script<W: World>($rig: &mut Rig<W>) $body
        compare(
          stringify!($name),
          |world| run(world, $sizes, script::<Sim>),
          |world| run(world, $sizes, script::<Linux>),
        );
      }
    )*
  };
}

/// Reads into `into`, once. With `wait_first` it waits for the socket before
/// the first try, too.
fn read(fd: i32, into: &mut Box<[u8; 8]>, wait_first: bool, user_data: u64) -> io_uring_sqe {
  let flags = if wait_first {
    IoringRecvFlags::POLL_FIRST
  } else {
    IoringRecvFlags::empty()
  };
  io_uring_sqe {
    ioprio: ioprio_union { recv_flags: flags },
    ..entry::read(fd, into.as_mut_ptr(), 8, user_data)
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
    let counter = rig.world.new_counter();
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
    let ready = rig.world.new_counter();
    rig.world.signal(&ready);
    let idle = rig.world.new_counter();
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
    let taken = [&ready, &idle].map(|fd| rig.world.empty(fd));
    rig.note(format!("taken: {taken:?}"));
  }

  /// A cancel has a completion of its own, and its target ends with one that
  /// says so. A target that is over, or never was, is not found.
  fn cancel(rig, SIZES) {
    let counter = rig.world.new_counter();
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
    let counter = rig.world.new_counter();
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
    let counter = rig.world.new_counter();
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
    let (near, far) = rig.world.pair();
    let fd = rig.world.number(&near);
    rig.world.send(&far, b"x");
    let mut bytes = [(); 2].map(|()| Box::new([0_u8; 8]));
    rig.push(read(fd, &mut bytes[0], true, 1));
    rig.push(read(fd, &mut bytes[1], true, 1));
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
    let counters = [(); 5].map(|()| rig.world.new_counter());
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
    let counter = Arc::new(rig.world.new_counter());
    let fd = rig.world.number(&counter);
    for (number, within) in [(1, None), (2, Some(Duration::MAX)), (3, Some(Duration::from_secs(60)))] {
      rig.push(entry::poll(fd, PollFlags::IN, number));
      let soon = rig.world.signal_soon(&counter);
      rig.enter(1, within);
      drop(soon);
      rig.reap();
      let taken = rig.world.empty(&counter);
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
    let counter = rig.world.new_counter();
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
    let counter = rig.world.new_counter();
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
      rig.world.empty(&counter);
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
    let (near, far) = rig.world.pair();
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
    let idle = rig.world.new_counter();
    let idle_fd = rig.world.number(&idle);
    rig.push(entry::poll(idle_fd, PollFlags::IN, 1));
    rig.turn();
    let (near, far) = rig.world.pair();
    let fd = rig.world.number(&near);
    rig.push(entry::poll(fd, PollFlags::IN, 2));
    rig.turn();
    rig.reap();
    rig.world.send(&far, b"x");
    rig.turn();
    rig.reap();
    let mut byte = Box::new([0_u8; 8]);
    rig.push(read(fd, &mut byte, false, 3));
    rig.enter(1, None);
    rig.reap();
    rig.note(format!("got: {byte:?}"));
    drop(near);
    let ends = rig.world.ends(&far);
    rig.note(format!("the far end sees the end: {ends}"));
  }

  /// A peer that goes away wakes a poll, and a read then finds the end.
  fn a_peer_that_goes_away(rig, SIZES) {
    let (near, far) = rig.world.pair();
    let fd = rig.world.number(&near);
    rig.push(entry::poll(fd, PollFlags::IN, 1));
    rig.turn();
    rig.reap();
    drop(far);
    rig.turn();
    rig.reap();
    let mut bytes = Box::new([0_u8; 8]);
    rig.push(read(fd, &mut bytes, false, 2));
    rig.enter(1, None);
    rig.reap();
  }

  /// When the ring goes, the operations in flight go, and the files that they
  /// held.
  fn the_ring_goes_first(rig, SIZES) {
    let (near, far) = rig.world.pair();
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

  /// A receive takes the buffers in the order in which they were lent, has a
  /// completion for each, and goes on until the stream ends.
  fn receive(rig, SIZES) {
    let (near, far) = rig.world.pair();
    let fd = rig.world.number(&near);
    rig.shelve(8);
    for numbers in [3..5, 0..3, 5..8] {
      rig.lend(numbers);
    }
    rig.push(entry::receive(fd, 0, true, 1));
    rig.turn();
    rig.reap();
    rig.world.send(&far, b"abc");
    rig.flags();
    rig.turn();
    rig.reap();
    rig.world.send(&far, b"twenty bytes in three");
    rig.turn();
    rig.reap();
    rig.world.send(&far, b"end");
    drop(far);
    rig.turn();
    rig.reap();
    // It is over. Another one finds the same end.
    rig.push(entry::receive(fd, 0, true, 2));
    rig.turn();
    rig.reap();
  }

  /// Without a buffer a receive waits for its socket all the same. It ends when
  /// there is something to receive, and nothing is lost.
  fn receive_without_a_buffer(rig, SIZES) {
    let (near, far) = rig.world.pair();
    let fd = rig.world.number(&near);
    rig.shelve(4);
    rig.push(entry::receive(fd, 0, true, 1));
    rig.turn();
    rig.reap();
    rig.world.send(&far, b"abc");
    rig.turn();
    rig.reap();
    rig.push(entry::receive(fd, 0, true, 2));
    rig.turn();
    rig.reap();
    // It takes the only one. Whether it goes on then depends on the kernel.
    rig.lend(0..1);
    rig.push(entry::receive(fd, 0, true, 3));
    rig.turn();
    rig.reap();
    rig.lend(1..4);
    rig.push(entry::cancel(3, 4));
    rig.turn();
    rig.reap();
    // A group that nobody has registered has no buffer either.
    rig.world.send(&far, b"def");
    rig.push(entry::receive(fd, 1, true, 5));
    rig.turn();
    rig.reap();
  }

  /// The other end sends something and goes, before the receive comes or after
  /// that. TCP says that there is more behind the last bytes, unless the end is a
  /// reset. A Unix socket never does, from the release on in which it says when it
  /// is empty. A receive that has come later then waits for ever. Another one finds
  /// the end.
  fn receive_behind_the_end(rig, SIZES) {
    rig.shelve(8);
    rig.lend(0..8);
    let ends = [("a pair", false, false), ("TCP", true, false), ("a reset", true, true)];
    let ends = ends.iter().flat_map(|end| [(end, true), (end, false)]);
    for (number, (&(what, tcp, reset), comes_first)) in (0..).step_by(3).zip(ends) {
      rig.note(format!("{what}, and the receive comes first: {comes_first}"));
      let (near, far) = if tcp { rig.world.connection() } else { rig.world.pair() };
      let fd = rig.world.number(&near);
      if comes_first {
        rig.push(entry::receive(fd, 0, true, number));
        rig.turn();
      }
      rig.world.send(&far, b"abc");
      if reset {
        rig.world.reset(far);
      } else {
        drop(far);
      }
      rig.world.wait_until(&near, PollFlags::RDHUP);
      if !comes_first {
        rig.push(entry::receive(fd, 0, true, number));
      }
      rig.turn();
      rig.reap();
      rig.push(entry::receive(fd, 0, true, number + 1));
      rig.turn();
      rig.reap();
      rig.push(entry::cancel(number, number + 2));
      rig.turn();
      rig.reap();
    }
  }

  /// A receive that does not go on takes one buffer, and is over. So the one behind
  /// the last bytes always finds the end.
  fn receive_once(rig, SIZES) {
    let (near, far) = rig.world.pair();
    let fd = rig.world.number(&near);
    rig.shelve(8);
    rig.push(entry::receive(fd, 0, false, 1));
    rig.turn();
    rig.reap();
    // It has waited for this without a buffer.
    rig.world.send(&far, b"twenty bytes in three");
    rig.turn();
    rig.reap();
    rig.lend(0..8);
    for number in 2..=4 {
      rig.push(entry::receive(fd, 0, false, number));
      rig.turn();
      rig.reap();
    }
    rig.push(entry::receive(fd, 0, false, 5));
    rig.turn();
    rig.push(entry::cancel(5, 6));
    rig.turn();
    rig.reap();
    rig.push(entry::receive(fd, 0, false, 7));
    rig.turn();
    rig.world.send(&far, b"end");
    drop(far);
    rig.turn();
    rig.reap();
    rig.push(entry::receive(fd, 0, false, 8));
    rig.turn();
    rig.reap();
  }

  /// A TCP socket says when it is empty. Linux 6.1 asks for the next buffer all the
  /// same, and ends for want of one.
  fn receive_the_last_buffer(rig, SIZES) {
    let (near, far) = rig.world.connection();
    let fd = rig.world.number(&near);
    rig.shelve(2);
    rig.lend(0..1);
    rig.push(entry::receive(fd, 0, true, 2));
    rig.turn();
    rig.reap();
    rig.world.send(&far, b"abc");
    rig.enter(1, None);
    rig.reap();
    rig.push(entry::cancel(2, 3));
    rig.turn();
    rig.reap();
  }

  /// A cancel ends a receive, also one whose socket has something by then. What it
  /// has stays there for the next one.
  fn cancel_of_a_receive(rig, SIZES) {
    let (near, far) = rig.world.pair();
    let fd = rig.world.number(&near);
    rig.shelve(4);
    rig.lend(0..4);
    rig.push(entry::receive(fd, 0, true, 1));
    rig.turn();
    rig.push(entry::cancel(1, 2));
    rig.turn();
    rig.reap();
    rig.push(entry::receive(fd, 0, true, 3));
    rig.turn();
    rig.world.send(&far, b"abc");
    rig.push(entry::cancel(3, 4));
    rig.turn();
    rig.reap();
    rig.push(entry::receive(fd, 0, true, 5));
    // This one is found although it works already.
    rig.push(entry::cancel(5, 6));
    rig.turn();
    rig.reap();
    rig.push(entry::receive(fd, 0, true, 7));
    rig.turn();
    rig.reap();
    rig.push(entry::cancel(7, 8));
    rig.turn();
    rig.reap();
  }

  /// When the queue is full, a receive ends with the bytes for which there is no
  /// room to say that there is more. Linux 6.6 keeps some instead.
  fn receive_into_a_full_queue(rig, Sizes { submissions: 4, completions: 4 }) {
    let (near, far) = rig.world.pair();
    let fd = rig.world.number(&near);
    rig.shelve(8);
    rig.lend(0..8);
    rig.push(entry::receive(fd, 0, true, 1));
    rig.turn();
    rig.world.send(&far, b"one-----two-----three---four----five----six-----");
    rig.turn();
    rig.reap();
    rig.flags();
    rig.turn();
    rig.reap();
    rig.push(entry::receive(fd, 0, true, 2));
    rig.turn();
    rig.reap();
    rig.push(entry::cancel_all(3));
    rig.turn();
    rig.reap();
  }

  /// A send is over as soon as the socket has taken the bytes. One of nothing is
  /// too.
  fn send_a_little(rig, SIZES) {
    for (near, far) in [rig.world.pair(), rig.world.connection()] {
      let fd = rig.world.number(&near);
      let bytes = b"abc".to_vec();
      rig.push(send(fd, &bytes, 1));
      rig.turn();
      rig.reap();
      rig.push(send(fd, &[], 2));
      rig.turn();
      rig.reap();
      rig.world.wait_until(&far, PollFlags::IN);
      let got = rig.world.read(&far, 9);
      rig.note(format!("got: {got:?}"));
    }
  }

  /// A send waits while the socket has no room, and a cancel ends it then. It goes
  /// on when the other end has read enough.
  fn send_waits_for_room(rig, SIZES) {
    let (near, far) = rig.world.pair();
    let fd = rig.world.number(&near);
    rig.world.fill(&near);
    let bytes = b"abc".to_vec();
    rig.push(send(fd, &bytes, 1));
    rig.turn();
    rig.reap();
    rig.push(entry::cancel(1, 2));
    rig.turn();
    rig.reap();
    rig.push(send(fd, &bytes, 3));
    rig.turn();
    rig.reap();
    let before = rig.world.read(&far, usize::MAX);
    rig.note(format!("dots alone: {}", before.iter().all(|byte| *byte == b'.')));
    rig.turn();
    rig.reap();
    let got = rig.world.read(&far, 9);
    rig.note(format!("got: {got:?}"));
  }

  /// Nobody is at the other end. A Unix socket says so at once. TCP takes some bytes
  /// first, and finds out when the answer comes. An end that was shut down says so
  /// at once, too.
  fn send_to_nobody(rig, SIZES) {
    let bytes = b"abc".to_vec();
    for tcp in [false, true] {
      let (near, far) = if tcp { rig.world.connection() } else { rig.world.pair() };
      let fd = rig.world.number(&near);
      drop(far);
      rig.world.wait_until(&near, PollFlags::RDHUP);
      rig.push(send(fd, &bytes, 1));
      rig.turn();
      rig.reap();
      rig.world.wait_until(&near, PollFlags::HUP);
      rig.push(send(fd, &bytes, 2));
      rig.turn();
      rig.reap();
      let (near, far) = if tcp { rig.world.connection() } else { rig.world.pair() };
      let fd = rig.world.number(&near);
      rig.world.shutdown(&near, Shutdown::Write).unwrap();
      let ends = rig.world.ends(&far);
      rig.note(format!("the far end sees the end: {ends}"));
      rig.push(send(fd, &bytes, 3));
      rig.turn();
      rig.reap();
    }
  }

  /// A send that waits for room fails as soon as its direction ends, though a Unix
  /// socket never says that it is ready for one then.
  fn shutdown_under_a_send(rig, SIZES) {
    let bytes = b"abc".to_vec();
    for reads in [true, false] {
      let (near, far) = rig.world.pair();
      let fd = rig.world.number(&near);
      rig.world.fill(&near);
      rig.push(send(fd, &bytes, 1));
      rig.turn();
      rig.reap();
      rig.world.shutdown(&near, Shutdown::Write).unwrap();
      rig.turn();
      rig.reap();
      if reads {
        rig.world.read(&far, usize::MAX);
      } else {
        rig.world.shutdown(&near, Shutdown::Read).unwrap();
      }
      rig.turn();
      rig.reap();
    }
  }

  /// A receive ends when its own side wants nothing more.
  fn shutdown_under_a_receive(rig, SIZES) {
    for (near, _far) in [rig.world.pair(), rig.world.connection()] {
      let fd = rig.world.number(&near);
      let mut place = Box::new([0; 8]);
      rig.push(read(fd, &mut place, false, 1));
      rig.turn();
      rig.reap();
      rig.world.shutdown(&near, Shutdown::Read).unwrap();
      rig.turn();
      rig.reap();
    }
  }

  /// The same behind bytes that have come. TCP says that there is more behind the last
  /// ones if its peer has ended its side, but not if this side has. So a receive that
  /// goes on, and is started after that, waits for ever. Another one finds the end.
  fn receive_behind_a_shutdown(rig, SIZES) {
    rig.shelve(8);
    rig.lend(0..8);
    let ends = [("a pair", false), ("TCP", true)];
    let ends = ends.iter().flat_map(|end| [(end, true), (end, false)]);
    for (number, (&(what, tcp), comes_first)) in (0..).step_by(3).zip(ends) {
      rig.note(format!("{what}, and the receive comes first: {comes_first}"));
      let (near, far) = if tcp { rig.world.connection() } else { rig.world.pair() };
      let fd = rig.world.number(&near);
      if comes_first {
        rig.push(entry::receive(fd, 0, true, number));
        rig.turn();
      }
      rig.world.send(&far, b"abc");
      rig.world.wait_until(&near, PollFlags::IN);
      rig.world.shutdown(&near, Shutdown::Read).unwrap();
      if !comes_first {
        rig.push(entry::receive(fd, 0, true, number));
      }
      rig.turn();
      rig.reap();
      rig.push(entry::receive(fd, 0, true, number + 1));
      rig.turn();
      rig.reap();
      rig.push(entry::cancel(number, number + 2));
      rig.turn();
      rig.reap();
    }
  }

  /// A connect is over when the connection is there, or when it is clear that it
  /// will not be.
  fn connect(rig, SIZES) {
    let listener = rig.world.listener();
    let to = rig.world.address(&listener);
    let near = rig.world.socket();
    rig.connect(&near, to, 0, 1);
    rig.enter(1, None);
    rig.reap();
    let far = rig.world.accept(&listener);
    let fd = rig.world.number(&near);
    let bytes = b"abc".to_vec();
    rig.push(send(fd, &bytes, 2));
    rig.turn();
    rig.reap();
    rig.world.wait_until(&far, PollFlags::IN);
    let got = rig.world.read(&far, 9);
    rig.note(format!("got: {got:?}"));
    rig.connect(&near, to, 1, 3);
    rig.turn();
    rig.reap();
    // Nobody listens there any more.
    drop(listener);
    let other = rig.world.socket();
    rig.connect(&other, to, 2, 4);
    rig.enter(1, None);
    rig.reap();
    let counter = rig.world.new_counter();
    rig.connect(&counter, to, 3, 5);
    rig.turn();
    rig.reap();
  }

  /// A connect waits while nobody answers, and a cancel ends it.
  fn cancel_of_a_connect(rig, SIZES) {
    let listener = rig.world.full_listener();
    let to = rig.world.address(&listener);
    let near = rig.world.socket();
    rig.connect(&near, to, 0, 1);
    rig.enter(1, Some(BRIEFLY));
    rig.reap();
    rig.push(entry::cancel(1, 2));
    rig.turn();
    rig.reap();
  }

  /// Without a connection a send and a receive fail, and no buffer is lost. Behind a
  /// connect they wait for it. A second connect is one too many, also when the first
  /// was cancelled.
  fn before_the_connection(rig, SIZES) {
    let listener = rig.world.full_listener();
    let to = rig.world.address(&listener);
    let near = rig.world.socket();
    let fd = rig.world.number(&near);
    let bytes = b"abc".to_vec();
    let mut place = Box::new([0; 8]);
    rig.push(send(fd, &bytes, 1));
    rig.push(read(fd, &mut place, false, 2));
    rig.turn();
    rig.reap();
    rig.push(read(fd, &mut place, true, 3));
    rig.turn();
    rig.reap();
    rig.shelve(4);
    rig.lend(0..4);
    for goes_on in [true, false] {
      rig.push(entry::receive(fd, 0, goes_on, 9));
      rig.turn();
      rig.reap();
    }
    rig.connect(&near, to, 0, 4);
    rig.push(send(fd, &bytes, 5));
    rig.push(entry::receive(fd, 0, true, 6));
    rig.enter(1, Some(BRIEFLY));
    rig.reap();
    rig.connect(&near, to, 1, 7);
    rig.turn();
    rig.reap();
    for number in 4..7 {
      rig.push(entry::cancel(number, 10 + number));
    }
    rig.turn();
    rig.reap();
    rig.connect(&near, to, 2, 8);
    rig.turn();
    rig.reap();
  }

  /// A send and a receive that come right behind a connect go on when the connection
  /// is there.
  fn right_behind_a_connect(rig, SIZES) {
    let listener = rig.world.listener();
    let to = rig.world.address(&listener);
    let near = rig.world.socket();
    let fd = rig.world.number(&near);
    let bytes = b"abc".to_vec();
    let mut place = Box::new([0; 8]);
    rig.connect(&near, to, 0, 1);
    rig.push(send(fd, &bytes, 2));
    rig.push(read(fd, &mut place, false, 3));
    rig.enter(2, None);
    rig.reap();
    let far = rig.world.accept(&listener);
    rig.world.wait_until(&far, PollFlags::IN);
    let got = rig.world.read(&far, 9);
    rig.note(format!("got: {got:?}"));
    rig.world.send(&far, b"def");
    rig.enter(1, None);
    rig.reap();
    rig.note(format!("read: {:?}", &place[..3]));
  }

  /// What the kernel wants of a group.
  fn refused_groups(rig, SIZES) {
    rig.shelve(4);
    let good = rig.shelf.as_ref().unwrap().ring.registration(0);
    // There is one already.
    rig.register(good);
    for entries in [0, 3, 65_536] {
      let mut bad = good;
      (bad.bgid, bad.ring_entries) = (1, entries);
      rig.register(bad);
    }
    for at in [0, 8] {
      let mut bad = good;
      bad.bgid = 1;
      bad.ring_addr.ptr = if at == 0 {
        core::ptr::null_mut()
      } else {
        bad.ring_addr.ptr.wrapping_byte_add(at)
      };
      rig.register(bad);
    }
  }

  /// An accept brings one connection, and the address of its peer.
  fn accept(rig, SIZES) {
    let listener = rig.world.listener();
    for number in 1..=2 {
      rig.accept(&listener, number, number.into());
    }
    rig.turn();
    rig.reap();
    let mut ends = Vec::new();
    for _ in 0..2 {
      let (far, address) = rig.world.connect(&listener);
      rig.enter(1, None);
      let mut accepted = rig.accepted(|number| number as u32);
      let (near, from) = accepted.pop().unwrap();
      rig.note(format!("the peer's address: {}", from == Some(address)));
      rig.world.send(&far, b"abc");
      let mut bytes = Box::new([0; 8]);
      let fd = rig.world.number(&near);
      rig.push(read(fd, &mut bytes, false, 9));
      rig.enter(1, None);
      rig.reap();
      rig.note(format!("got: {bytes:?}"));
      ends.push(near);
    }
    // There is one before the accept.
    let (_far, _) = rig.world.connect(&listener);
    rig.accept(&listener, 3, 3);
    rig.enter(1, None);
    rig.accepted(|_| 3);
  }

  /// An accept that waits can be cancelled, and one of something that listens to
  /// nobody fails.
  fn accept_nobody(rig, SIZES) {
    let listener = rig.world.listener();
    rig.accept(&listener, 0, 1);
    rig.turn();
    rig.push(entry::cancel(1, 2));
    rig.turn();
    rig.reap();
    let counter = rig.world.new_counter();
    rig.accept(&counter, 1, 3);
    let (near, _far) = rig.world.pair();
    rig.accept(&near, 2, 4);
    rig.turn();
    rig.reap();
  }

  /// The kernel gives the whole length of an address, and writes no more of it than
  /// there is room for.
  fn accept_a_long_address(rig, SIZES) {
    let (listener, _peer) = rig.world.unix_connection();
    // SAFETY: no accept has a field yet.
    let field = |field| unsafe { rig.fields.ready(field) }.unwrap();
    let ((address, len), (_, next)) = (field(1), field(2));
    rig.accept(&listener, 1, 1);
    rig.enter(1, None);
    let (_, from) = rig.accepted(|_| 1).pop().unwrap();
    // SAFETY: the accept is over. The field was initialized.
    let family = unsafe { address.cast::<u16>().read() };
    // SAFETY: as above.
    let len = unsafe { len.read() };
    // SAFETY: no accept has had this field.
    let next = unsafe { next.read() };
    rig.note(format!("from {from:?}: family {family}, {len} bytes, and behind them {next}"));
  }

  /// A connection that is closed while an accept waits is closed for its peer too.
  fn close_beside_an_accept(rig, SIZES) {
    let listener = rig.world.listener();
    let (far, _) = rig.world.connect(&listener);
    rig.accept(&listener, 0, 1);
    rig.enter(1, None);
    let (near, _) = rig.accepted(|_| 0).pop().unwrap();
    rig.accept(&listener, 1, 2);
    rig.turn();
    let fd = rig.world.number(&near);
    rig.shelve(2);
    rig.lend(0..2);
    rig.push(entry::receive(fd, 0, true, 3));
    rig.turn();
    rig.push(entry::cancel(3, 4));
    rig.turn();
    rig.reap();
    let goes_on = rig.world.goes_on(&far);
    drop(near);
    let ends = rig.world.ends(&far);
    rig.note(format!("the far end goes on: {goes_on}, and then sees the end: {ends}"));
    rig.push(entry::cancel(2, 5));
    rig.turn();
    rig.reap();
  }
}

/// A whole ring under a script, and what the script has seen.
struct Stage<W: World> {
  world: W,
  /// `None` once the script has ended it.
  ring: Option<Driver<W>>,
  /// The pool that the ring receives into: three slots, of which it lends two.
  pool: LocalSlabPool,
  /// What it has received, until the script gives it back.
  held: VecDeque<SlabLease>,
  /// The connections that it has accepted.
  accepted: Vec<Key>,
  trace: Vec<String>,
}

impl<W: World> Stage<W> {
  fn note(&mut self, line: impl Into<String>) {
    self.trace.push(line.into());
  }

  fn ring(&mut self) -> &mut Driver<W> {
    self.ring.as_mut().unwrap()
  }

  /// A Unix socket of the ring, and its other end.
  fn adopt(&mut self) -> (Key, W::Fd) {
    let ends = self.world.pair();
    self.adopt_one_of(ends)
  }

  /// The same, for one end of a TCP connection.
  fn adopt_tcp(&mut self) -> (Key, W::Fd) {
    let ends = self.world.connection();
    self.adopt_one_of(ends)
  }

  fn adopt_one_of(&mut self, (near, far): (W::Fd, W::Fd)) -> (Key, W::Fd) {
    (self.adopt_end(near), far)
  }

  fn adopt_end(&mut self, near: W::Fd) -> Key {
    match self.ring().adopt(near) {
      Ok(socket) => socket,
      Err(_) => panic!("the ring has no place left"),
    }
  }

  /// Waits until `socket` is ready for `events`, without the ring.
  fn wait_until(&self, socket: Key, events: PollFlags) {
    let ring = self.ring.as_ref().unwrap();
    let fd = ring.descriptor(socket).unwrap();
    self.world.wait_until(fd, events);
  }

  /// Receives from more connections than there are buffers for. Those that find
  /// none wait in the ring, and go on when there is one again.
  fn receive_in_line(&mut self, ends: Vec<(Key, W::Fd)>) {
    for (token, (socket, _)) in (0..).zip(&ends) {
      self.recv(*socket, token);
    }
    self.turn(Wait::now());
    for (socket, far) in &ends {
      self.world.send(far, b"x");
      self.wait_until(*socket, PollFlags::IN);
    }
    for _ in 0..10 {
      self.turn(Wait::up_to(BRIEFLY));
      self.events();
      self.give_back();
    }
    self.slots();
  }

  /// Waits until `socket` can be read, once or again and again.
  fn poll(&mut self, socket: Key, standing: bool, token: u64) -> Key {
    let events = PollFlags::IN;
    let work = Work::Poll { events, standing };
    self.ring().start(work, Some(socket), token, None).unwrap()
  }

  /// Receives from `socket`.
  fn recv(&mut self, socket: Key, token: u64) -> Key {
    self.ring().recv(socket, 0, token).unwrap()
  }

  /// Sends `bytes` on `socket`.
  fn send(&mut self, socket: Key, bytes: impl Into<TxBuf>, token: u64) -> Key {
    match self.ring().send(socket, bytes.into(), token) {
      Ok(op) => op,
      Err((error, _)) => panic!("{error}"),
    }
  }

  /// Notes what `far` has received by now. There has to be something.
  fn read(&mut self, far: &W::Fd) {
    self.world.wait_until(far, PollFlags::IN);
    let got = self.world.read(far, 100);
    self.note(format!("got: {:?}", String::from_utf8_lossy(&got)));
  }

  /// Gives the ring back the oldest buffer that the script holds.
  fn give_back(&mut self) {
    if let Some(lease) = self.held.pop_front() {
      self.ring().recycle(lease);
    }
  }

  /// Connects to a listener that the ring has. Returns the peer's end.
  fn connect(&mut self, listener: Key) -> W::Fd {
    let ring = self.ring.as_ref().unwrap();
    self.world.connect(ring.descriptor(listener).unwrap()).0
  }

  fn turn(&mut self, wait: Wait) {
    let answer = self.ring().turn(wait);
    let (in_kernel, waiting) = (self.ring().in_kernel(), self.ring().waiting());
    self.note(format!(
      "turn: {answer:?}, {in_kernel} in the kernel, {waiting} wait"
    ));
  }

  /// How many slots the pool has.
  fn slots(&mut self) {
    let (class, _) = self.pool.classes().next().unwrap();
    let free = self.pool.stats(class).unwrap().free();
    self.note(format!("free slots: {free}"));
  }

  /// How many buffers the kernel can have, and how many are doubtful.
  fn buffers(&mut self) {
    let (lent, doubtful) = self.ring().buffers();
    self.note(format!("buffers: {lent} lent, {doubtful} doubtful"));
  }

  /// Reads every event. Those of the operations are noted by their numbers,
  /// since nobody promises their order. The others come behind them.
  fn events(&mut self) {
    let (mut ops, mut others) = (BTreeMap::<u64, Vec<String>>::new(), Vec::new());
    while let Some(happened) = self.ring().next() {
      let (token, event) = match happened {
        Happened::Went { token, result, .. } => (token, format!("goes on after {result:#x}")),
        Happened::Ended {
          token,
          result,
          lease,
          ..
        } => {
          let result = result.map_or_else(name, |result| format!("{result:#x}"));
          let data = lease.map(|lease| lease.data().to_vec());
          (token, format!("ends with {result}, {data:?}"))
        }
        Happened::Received { token, lease } => {
          let bytes = String::from_utf8_lossy(lease.data()).into_owned();
          self.held.push_back(lease);
          (token, format!("receives {bytes:?}"))
        }
        Happened::RecvEnded { token, why } => (token, format!("receives no more: {why:?}")),
        Happened::Accepted { token, result } => match result {
          Ok((socket, from)) => {
            self.accepted.push(socket);
            (
              token,
              format!("accepts, from an address: {}", from.is_some()),
            )
          }
          Err(errno) => (token, format!("accepts nobody: {}", name(errno))),
        },
        Happened::Connected { token, result } => match result {
          Ok(()) => (token, "connects".to_owned()),
          Err(errno) => (token, format!("does not connect: {}", name(errno))),
        },
        Happened::Sent {
          token,
          sent,
          failed,
          bytes,
        } => {
          let failed = failed.map(|errno| format!(", and fails with {}", name(errno)));
          let all = bytes.as_ref().map_or(sent, |bytes| bytes.data().len());
          let failed = failed.unwrap_or_default();
          (token, format!("has sent {sent} of {all}{failed}"))
        }
        Happened::Closed { token } => {
          others.push(format!("closed {token}"));
          continue;
        }
        Happened::Woken => {
          others.push("woken".to_owned());
          continue;
        }
      };
      ops.entry(token).or_default().push(event);
    }
    self.note(format!("events: {ops:?} {others:?}"));
    assert_eq!(self.ring().strays(), 0);
  }

  /// Reads every event, and notes only how many there were.
  fn count_events(&mut self) {
    let mut count = 0;
    while self.ring().next().is_some() {
      count += 1;
    }
    self.note(format!("events: {count} of them"));
  }
}

/// Runs `script` over a ring for `ops` operations. Returns what it saw.
fn stage<W: World>(world: W, ops: u32, script: fn(&mut Stage<W>)) -> Vec<String> {
  let config = PoolConfig::new().with_classes(&[ClassSpec::at_least(1, 3)]);
  let pool = LocalSlabPool::new(config).unwrap();
  let sizes = RingConfig::new(ops, 8).with_rx(2).resolve(&pool).unwrap();
  let mut stage = Stage {
    ring: Some(Driver::new(world.clone(), &sizes, &pool).unwrap()),
    world,
    pool,
    held: VecDeque::new(),
    accepted: Vec::new(),
    trace: Vec::new(),
  };
  script(&mut stage);
  stage.trace
}

/// Declares the scripts for a whole ring, each with the number of its
/// operations.
macro_rules! ring_scripts {
  ($($(#[$meta:meta])* fn $name:ident($stage:ident, $ops:expr) $body:block)*) => {
    $(
      $(#[$meta])*
      #[test]
      fn $name() {
        fn script<W: World>($stage: &mut Stage<W>) $body
        compare(
          stringify!($name),
          |world| stage(world, $ops, script::<Sim>),
          |world| stage(world, $ops, script::<Linux>),
        );
      }
    )*
  };
}

ring_scripts! {
  /// One operation is cancelled in the kernel, one before it gets there, and one
  /// after it is over.
  fn ring_cancel(stage, 8) {
    let (socket, far) = stage.adopt();
    let first = stage.poll(socket, false, 1);
    stage.turn(Wait::now());
    let second = stage.poll(socket, false, 2);
    let cancelled = [first, second].map(|op| stage.ring().cancel(op));
    stage.note(format!("cancelled: {cancelled:?}"));
    stage.turn(Wait::up_to(BRIEFLY));
    stage.events();
    stage.turn(Wait::up_to(BRIEFLY));
    stage.events();
    let third = stage.poll(socket, false, 3);
    stage.turn(Wait::now());
    stage.world.send(&far, b"x");
    stage.turn(Wait::forever());
    let cancelled = stage.ring().cancel(third);
    stage.turn(Wait::now());
    stage.events();
    let again = stage.ring().cancel(third);
    stage.note(format!("cancelled: {cancelled}, and once more: {again}"));
  }

  /// An operation that goes on is written again after each completion, until it
  /// is cancelled between two of them.
  fn ring_standing_poll(stage, 8) {
    let (socket, far) = stage.adopt();
    let op = stage.poll(socket, true, 1);
    stage.turn(Wait::now());
    stage.world.send(&far, b"x");
    for _ in 0..3 {
      stage.turn(Wait::forever());
      stage.events();
    }
    stage.turn(Wait::now());
    stage.ring().cancel(op);
    stage.turn(Wait::now());
    stage.events();
    stage.turn(Wait::up_to(BRIEFLY));
    stage.events();
  }

  /// The peer sees the end when the last operation is over, and not before.
  fn ring_close(stage, 8) {
    let (socket, far) = stage.adopt();
    let (idle, idle_far) = stage.adopt();
    stage.poll(idle, false, 9);
    stage.poll(socket, false, 1);
    stage.poll(socket, true, 2);
    stage.turn(Wait::now());
    stage.poll(socket, false, 3);
    let closed = stage.ring().close(socket, 4);
    let goes_on = stage.world.goes_on(&far);
    stage.note(format!("closed: {closed}, the far end goes on: {goes_on}"));
    stage.turn(Wait::now());
    stage.events();
    stage.turn(Wait::now());
    stage.events();
    let ends = stage.world.ends(&far);
    let goes_on = stage.world.goes_on(&idle_far);
    stage.note(format!("the far end sees the end: {ends}, the other goes on: {goes_on}"));
  }

  /// The kernel writes into a pool's slot, and the lease holds what it wrote.
  fn ring_read(stage, 8) {
    let pool = LocalSlabPool::new(PoolConfig::new()).unwrap();
    let (class, _) = pool.classes().next().unwrap();
    let (socket, far) = stage.adopt();
    for (token, bytes) in [(1, &b"some bytes"[..]), (2, &b"and more"[..])] {
      let lease = pool.checkout_slot(class);
      stage.ring().start(Work::Read, Some(socket), token, lease).unwrap();
      stage.turn(Wait::now());
      stage.events();
      stage.world.send(&far, bytes);
      stage.turn(Wait::forever());
      stage.events();
    }
    let lease = pool.checkout_slot(class);
    let read = stage.ring().start(Work::Read, Some(socket), 3, lease).unwrap();
    stage.turn(Wait::now());
    stage.ring().cancel(read);
    stage.turn(Wait::forever());
    stage.turn(Wait::now());
    stage.events();
    drop(far);
    let lease = pool.checkout_slot(class);
    stage.ring().start(Work::Read, Some(socket), 4, lease).unwrap();
    stage.turn(Wait::forever());
    stage.events();
  }

  /// Everything arrives in its order, in buffers that go round, and then the end.
  fn ring_receive(stage, 8) {
    let ends = [stage.adopt(), stage.adopt_tcp()];
    for (token, (socket, far)) in (1..).zip(ends) {
      stage.recv(socket, token);
      stage.turn(Wait::now());
      stage.events();
      for piece in ["one", "two", "three", "four", "five"] {
        stage.world.send(&far, piece.as_bytes());
        stage.turn(Wait::forever());
        stage.events();
        stage.give_back();
      }
      stage.slots();
      drop(far);
      stage.turn(Wait::forever());
      stage.events();
    }
  }

  /// The other end sends something and goes before the ring asks for anything. The
  /// receive brings the bytes, and then the end.
  fn ring_receive_behind_the_end(stage, 8) {
    let ends = [stage.adopt(), stage.adopt_tcp()];
    for (token, (socket, far)) in (1..).zip(ends) {
      stage.world.send(&far, b"last");
      drop(far);
      stage.wait_until(socket, PollFlags::RDHUP);
      stage.recv(socket, token);
      for _ in 0..3 {
        stage.turn(Wait::up_to(BRIEFLY));
        stage.events();
      }
      stage.buffers();
      stage.give_back();
    }
  }

  /// The peer resets the connection. The receive brings what came before that, and
  /// says that the connection has failed.
  fn ring_receive_until_a_reset(stage, 8) {
    let (socket, far) = stage.adopt_tcp();
    stage.recv(socket, 1);
    stage.turn(Wait::now());
    stage.world.send(&far, b"last");
    stage.world.reset(far);
    stage.wait_until(socket, PollFlags::RDHUP);
    for _ in 0..2 {
      stage.turn(Wait::up_to(BRIEFLY));
      stage.events();
    }
    stage.buffers();
  }

  /// Which ones have to wait depends on the kernel.
  fn ring_receives_wait(stage, 8) {
    let ends = (0..5).map(|_| stage.adopt()).collect();
    stage.receive_in_line(ends);
  }

  /// Here it also depends on the kernel whether an idle one is among them.
  fn ring_tcp_receives_wait(stage, 8) {
    let ends = (0..5).map(|_| stage.adopt_tcp()).collect();
    stage.receive_in_line(ends);
  }

  /// A receive is cancelled while it waits for its peer, while it waits for a
  /// buffer, and when it has brought something that nobody has read.
  fn ring_receive_cancelled(stage, 8) {
    let (first, first_far) = stage.adopt_tcp();
    let (second, second_far) = stage.adopt_tcp();
    let ops = [stage.recv(first, 1), stage.recv(second, 2)];
    stage.turn(Wait::now());
    stage.ring().cancel(ops[0]);
    stage.turn(Wait::now());
    stage.events();
    // It uses up every buffer, and the script keeps them all.
    stage.world.send(&second_far, &vec![b'x'; 5 * 4096]);
    stage.wait_until(second, PollFlags::IN);
    for _ in 0..3 {
      stage.turn(Wait::up_to(BRIEFLY));
      while let Some(happened) = stage.ring().next() {
        let Happened::Received { lease, .. } = happened else {
          panic!("not bytes: {happened:?}");
        };
        stage.held.push_back(lease);
      }
    }
    stage.slots();
    stage.ring().cancel(ops[1]);
    stage.turn(Wait::forever());
    stage.events();
    stage.held.clear();
    let third = stage.recv(first, 3);
    stage.turn(Wait::now());
    stage.world.send(&first_far, b"late");
    stage.turn(Wait::forever());
    stage.ring().cancel(third);
    stage.events();
    stage.turn(Wait::up_to(BRIEFLY));
    stage.events();
    // The entry of a Unix socket is over by then.
    let (unix, unix_far) = stage.adopt();
    let fourth = stage.recv(unix, 4);
    stage.turn(Wait::now());
    stage.world.send(&unix_far, b"late");
    stage.turn(Wait::forever());
    stage.ring().cancel(fourth);
    stage.events();
  }

  /// What has come in goes out again, and something else behind it. A socket takes
  /// one send at a time.
  fn ring_send(stage, 8) {
    for (socket, far) in [stage.adopt(), stage.adopt_tcp()] {
      stage.recv(socket, 1);
      stage.turn(Wait::now());
      stage.world.send(&far, b"echo");
      stage.turn(Wait::forever());
      stage.events();
      let lease = stage.held.pop_front().unwrap();
      let sends = [TxBuf::Received(RxBuf::new(lease, 0)), b", and more".to_vec().into()];
      for (token, bytes) in (2..).zip(sends) {
        stage.send(socket, bytes, token);
        let refused = stage.ring().send(socket, vec![0].into(), 9);
        let refused = refused.map_err(|(error, _)| error);
        stage.note(format!("another one: {refused:?}"));
        stage.turn(Wait::forever());
        stage.events();
      }
      stage.read(&far);
      stage.ring().close(socket, 4);
      stage.turn(Wait::forever());
      stage.events();
    }
  }

  /// A send waits until the peer has read enough. One that is cancelled meanwhile, or
  /// whose socket is closed, has sent nothing.
  fn ring_send_waits(stage, 8) {
    let (near, far) = stage.world.pair();
    stage.world.fill(&near);
    let (socket, far) = stage.adopt_one_of((near, far));
    let first = stage.send(socket, b"abc".to_vec(), 1);
    stage.turn(Wait::up_to(BRIEFLY));
    stage.events();
    stage.ring().cancel(first);
    stage.turn(Wait::forever());
    stage.events();
    stage.send(socket, b"def".to_vec(), 2);
    stage.turn(Wait::now());
    stage.events();
    stage.world.read(&far, usize::MAX);
    stage.turn(Wait::forever());
    stage.events();
    stage.read(&far);
    stage.world.fill(stage.ring.as_ref().unwrap().descriptor(socket).unwrap());
    stage.send(socket, b"ghi".to_vec(), 3);
    stage.turn(Wait::now());
    stage.ring().close(socket, 4);
    stage.turn(Wait::forever());
    stage.events();
  }

  /// A send that is longer than what a socket holds goes out in parts, and arrives
  /// whole. How many parts there are depends on the kernel.
  fn ring_send_long(stage, 8) {
    let ends = [stage.adopt(), stage.adopt_tcp()];
    let len = if cfg!(miri) { 30_000 } else { 3_000_000 };
    let bytes: Vec<u8> = (0..len).map(|at: u32| (at / 7) as u8).collect();
    for (token, (socket, far)) in (1..).zip(ends) {
      stage.send(socket, bytes.clone(), token);
      let (mut got, mut count) = (Vec::new(), None);
      while count.is_none() || got.len() < bytes.len() {
        stage.ring().turn(Wait::up_to(BRIEFLY)).unwrap();
        while let Some(happened) = stage.ring().next() {
          let Happened::Sent { sent, failed: None, .. } = happened else {
            panic!("not sent: {happened:?}");
          };
          count = Some(sent);
        }
        got.extend(stage.world.read(&far, 100_000));
      }
      stage.note(format!("sent: {count:?}, and all of it arrives: {}", got == bytes));
    }
  }

  /// One direction of a connection ends, and the other goes on.
  fn ring_shutdown(stage, 8) {
    for (socket, far) in [stage.adopt(), stage.adopt_tcp()] {
      stage.recv(socket, 1);
      stage.turn(Wait::now());
      let answer = stage.ring().shutdown(socket, Shutdown::Write);
      let ends = stage.world.ends(&far);
      stage.note(format!("shut down: {answer:?}, the far end sees the end: {ends}"));
      stage.send(socket, b"late".to_vec(), 2);
      stage.turn(Wait::forever());
      stage.events();
      stage.world.send(&far, b"still here");
      stage.turn(Wait::forever());
      stage.events();
      stage.give_back();
      drop(far);
      stage.turn(Wait::forever());
      stage.events();
    }
  }

  /// With both directions the receive of a socket ends, and nothing more goes out.
  fn ring_shutdown_of_both(stage, 8) {
    for (socket, far) in [stage.adopt(), stage.adopt_tcp()] {
      stage.recv(socket, 1);
      stage.turn(Wait::now());
      stage.events();
      let answer = stage.ring().shutdown(socket, Shutdown::Both);
      let ends = stage.world.ends(&far);
      stage.note(format!("shut down: {answer:?}, the far end sees the end: {ends}"));
      stage.send(socket, b"late".to_vec(), 2);
      for _ in 0..2 {
        stage.turn(Wait::up_to(BRIEFLY));
        stage.events();
      }
    }
  }

  /// Bytes are there when this side ends the direction in which they came. A receive
  /// that comes after that hands them over, and finds the end.
  fn ring_receive_behind_a_shutdown(stage, 8) {
    for how in [Shutdown::Read, Shutdown::Both] {
      for (socket, far) in [stage.adopt(), stage.adopt_tcp()] {
        stage.world.send(&far, b"abc");
        stage.wait_until(socket, PollFlags::IN);
        let answer = stage.ring().shutdown(socket, how);
        stage.note(format!("shut down: {answer:?}"));
        stage.recv(socket, 1);
        for _ in 0..2 {
          stage.turn(Wait::up_to(BRIEFLY));
          stage.events();
          stage.give_back();
        }
      }
    }
  }

  /// A client. It connects, asks, and receives the answer. Another one finds nobody,
  /// and a third is closed while it waits.
  fn ring_connect(stage, 8) {
    let listener = stage.world.listener();
    let to = stage.world.address(&listener);
    let near = stage.world.socket();
    let socket = stage.adopt_end(near);
    stage.ring().connect(socket, to, 1).unwrap();
    stage.turn(Wait::forever());
    stage.events();
    let far = stage.world.accept(&listener);
    stage.recv(socket, 2);
    stage.send(socket, b"request".to_vec(), 3);
    stage.turn(Wait::forever());
    stage.events();
    stage.read(&far);
    stage.world.send(&far, b"answer");
    stage.turn(Wait::forever());
    stage.events();
    stage.give_back();

    drop(listener);
    let near = stage.world.socket();
    let nobody = stage.adopt_end(near);
    stage.ring().connect(nobody, to, 4).unwrap();
    stage.turn(Wait::forever());
    stage.events();

    let full = stage.world.full_listener();
    let to = stage.world.address(&full);
    let near = stage.world.socket();
    let waits = stage.adopt_end(near);
    stage.ring().connect(waits, to, 5).unwrap();
    stage.turn(Wait::up_to(BRIEFLY));
    stage.events();
    stage.ring().close(waits, 6);
    stage.turn(Wait::forever());
    stage.events();
  }

  /// A server. It closes one connection while an accept waits for the next, and the
  /// peer sees the end.
  fn ring_accept(stage, 8) {
    let listener = stage.world.listener();
    let Ok(listener) = stage.ring().adopt(listener) else {
      panic!("the ring has no place left");
    };
    for token in 0..2 {
      stage.ring().accept(listener, token).unwrap();
    }
    stage.turn(Wait::now());
    stage.events();
    let far = stage.connect(listener);
    stage.turn(Wait::forever());
    stage.events();
    let socket = stage.accepted[0];
    stage.recv(socket, 10);
    stage.world.send(&far, b"hello");
    stage.turn(Wait::forever());
    stage.events();
    stage.give_back();
    stage.ring().close(socket, 11);
    stage.turn(Wait::forever());
    stage.events();
    let ends = stage.world.ends(&far);
    stage.note(format!("the far end sees the end: {ends}"));
    stage.ring().close(listener, 12);
    stage.turn(Wait::forever());
    stage.events();
  }

  /// A wake from another thread while the ring waits, one before it does, and
  /// one in a wait for more, which ends with its time.
  fn ring_wake(stage, 8) {
    let counter = Arc::clone(stage.ring().counter());
    let soon = stage.world.signal_soon(&counter);
    stage.turn(Wait::forever());
    drop(soon);
    stage.events();
    stage.world.signal(&counter);
    stage.world.signal(&counter);
    stage.turn(Wait::forever());
    stage.events();
    stage.turn(Wait::up_to(BRIEFLY));
    stage.events();
    stage.world.signal(&counter);
    stage.turn(Wait::batch(2, BRIEFLY));
    stage.events();
  }

  /// More operations than one call submits, and more cancels than can be under
  /// way at once.
  fn ring_many(stage, 300) {
    let (socket, far) = stage.adopt();
    let ops: Vec<Key> = (0..300).map(|token| stage.poll(socket, false, token)).collect();
    stage.turn(Wait::now());
    stage.count_events();
    for op in &ops {
      assert!(stage.ring().cancel(*op));
    }
    for _ in 0..12 {
      stage.turn(Wait::now());
      stage.count_events();
    }
    for token in 0..300 {
      stage.poll(socket, false, token);
    }
    stage.turn(Wait::now());
    stage.world.send(&far, b"x");
    stage.turn(Wait::batch(50, Duration::ZERO));
    stage.count_events();
    for _ in 0..16 {
      stage.turn(Wait::now());
      stage.count_events();
    }
  }

  /// A ring that is finished, and one that is dropped, with everything in
  /// flight.
  fn ring_end(stage, 8) {
    let (socket, far) = stage.adopt();
    let (closing, closing_far) = stage.adopt();
    for (token, socket) in [(1, socket), (2, closing)] {
      stage.poll(socket, false, token);
      stage.poll(socket, true, 10 + token);
    }
    stage.recv(socket, 20);
    stage.turn(Wait::now());
    stage.poll(socket, false, 3);
    stage.ring().close(closing, 4);
    let left = stage.ring().finish(Duration::from_secs(1));
    let ends = stage.world.ends(&closing_far);
    let goes_on = stage.world.goes_on(&far);
    stage.note(format!("left: {left}, ends: {ends}, goes on: {goes_on}"));
    stage.poll(socket, true, 5);
    stage.recv(socket, 21);
    stage.turn(Wait::now());
    stage.slots();
    stage.ring = None;
    let ends = stage.world.ends(&far);
    stage.note(format!("the far end sees the end: {ends}"));
    stage.slots();
  }
}
