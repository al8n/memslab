//! The link-time half of the ring's promise that it does not panic.
//!
//! Each public function of a ring that is there, and its drop, is wrapped below
//! in a `#[no_panic]` shim. A shim whose body still holds a panic edge after
//! optimization refers to a symbol that nothing defines, so the release build
//! of this binary fails to link, and the error names the shim.
//!
//! A link proves something only about the shims that the linker was handed. So
//! every shim is called, takes its arguments through `black_box`, is never
//! inlined, and returns its answer through `black_box`. `ci/no_panic_shims.py`
//! runs the binary, and finds each shim by name in its symbol table.
//!
//! `Ring::new` has no shim. It runs once, at startup, and can panic only where
//! rustix tests that the kernel has answered with a descriptor or an error.
//!
//! LLVM proves it for the copy of each function that this crate gets. So every
//! function of the ring is generic or `#[inline]` if a shim reaches it, and also
//! if it can drop a lease: otherwise the ring's crate has the only copy of what
//! frees a pool, and nobody else sees into that.
//!
//! In a debug build the attribute is off, and the binary only runs the shims.
//!
//! ```text
//! python3 ci/no_panic_shims.py --package uring-no-panic-shims
//! ```

#![cfg(target_os = "linux")]

use std::{
  hint::black_box,
  net::{Shutdown, SocketAddr, TcpListener, TcpStream},
  os::fd::{AsRawFd, OwnedFd},
  process::ExitCode,
  time::Duration,
};

use memslab::{LocalSlabPool, PoolConfig, SizeClass, SlabLease};
use memslab_uring::{
  Event, OpId, Refused, ResolvedRing, Ring, RingConfig, RxBuf, Socket, TxBuf, Unfinished, Wait,
  Waker,
};
use rustix::{
  io::write,
  net::{AddressFamily, SocketFlags, SocketType, socket_with, socketpair},
};

/// One shim: `#[no_panic]` in a release build, never inlined, and its answer
/// through `black_box`, so the call to it cannot be deleted.
macro_rules! shim {
  ($(#[$meta:meta])* fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $ret:ty $body:block) => {
    $(#[$meta])*
    #[cfg_attr(not(debug_assertions), no_panic::no_panic)]
    #[inline(never)]
    fn $name($($arg: $ty),*) -> $ret {
      // The shim's own name, through `black_box`: no two shims compile to the
      // same code, so LLVM merges none of them away and each keeps its symbol.
      ::std::hint::black_box(::core::stringify!($name));
      ::std::hint::black_box($body)
    }
  };
}

/// Declares the shims, and `SHIMS`, their names: a shim cannot be declared
/// and left out of the list the symbol check reads.
macro_rules! shims {
  ($($(#[$meta:meta])* fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $ret:ty $body:block)*) => {
    $(
      shim! {
        $(#[$meta])*
        fn $name($($arg: $ty),*) -> $ret $body
      }
    )*

    /// Every shim's name, in declaration order.
    const SHIMS: &[&str] = &[$(::core::stringify!($name)),*];
  };
}

shims! {
  /// The configuration's checks, and what follows from them.
  fn shim_resolve(config: &RingConfig, rx: &LocalSlabPool) -> Option<ResolvedRing> {
    config.resolve(rx).ok()
  }

  fn shim_footprint(ring: &ResolvedRing) -> usize {
    ring.footprint()
  }

  /// A socket that finds a place, or a refusal whose descriptor is closed here.
  fn shim_adopt(ring: &mut Ring, fd: OwnedFd) -> Option<Socket> {
    ring.adopt(fd).ok()
  }

  /// A refusal, which gives the descriptor back.
  fn shim_refused(ring: &mut Ring, fd: OwnedFd) -> Option<OwnedFd> {
    ring.adopt(fd).err().map(Refused::into_inner)
  }

  fn shim_descriptor(ring: &Ring, socket: Socket) -> i32 {
    ring.descriptor(socket).map_or(-1, |fd| fd.as_raw_fd())
  }

  fn shim_accept(ring: &mut Ring, listener: Socket, token: u64) -> Option<OpId> {
    ring.accept(listener, token).ok()
  }

  fn shim_recv(ring: &mut Ring, socket: Socket, class: SizeClass, token: u64) -> Option<OpId> {
    ring.recv(socket, class, token).ok()
  }

  fn shim_recycle(ring: &mut Ring, buf: RxBuf) -> bool {
    ring.recycle(buf);
    true
  }

  fn shim_data(buf: &RxBuf) -> usize {
    buf.data().len()
  }

  fn shim_data_mut(buf: &mut RxBuf) -> usize {
    let bytes = buf.data_mut();
    bytes.fill(0);
    bytes.len()
  }

  fn shim_into_lease(buf: RxBuf) -> SlabLease {
    buf.into_lease()
  }

  fn shim_connect(ring: &mut Ring, socket: Socket, to: SocketAddr, token: u64) -> Option<OpId> {
    ring.connect(socket, to, token).ok()
  }

  /// A send, or a refusal whose bytes are dropped here: a lease or a reader of a
  /// shared one, a vector, or a buffer that was received.
  fn shim_send(ring: &mut Ring, socket: Socket, bytes: TxBuf, token: u64) -> Option<OpId> {
    ring.send(socket, bytes, token).ok()
  }

  /// A refusal, which gives the bytes back.
  fn shim_send_refused(ring: &mut Ring, socket: Socket, bytes: TxBuf) -> Option<TxBuf> {
    ring.send(socket, bytes, 0).err().map(Refused::into_inner)
  }

  fn shim_tx_data(bytes: &TxBuf) -> usize {
    bytes.data().len()
  }

  fn shim_shutdown(ring: &mut Ring, socket: Socket, how: Shutdown) -> bool {
    ring.shutdown(socket, how).is_ok()
  }

  fn shim_close(ring: &mut Ring, socket: Socket, token: u64) -> bool {
    ring.close(socket, token).is_ok()
  }

  fn shim_cancel(ring: &mut Ring, op: OpId) -> bool {
    ring.cancel(op)
  }

  fn shim_turn(ring: &mut Ring, wait: Wait) -> bool {
    ring.turn(wait).is_ok()
  }

  /// The next event, dropped here: 0 for none, 1 for a wake, 2 for a close, 3
  /// for the end of a receive, 4 for bytes, 5 for a send, 6 for a connection, and 7
  /// for the rest.
  fn shim_next_event(ring: &mut Ring) -> u32 {
    match ring.next_event() {
      None => 0,
      Some(Event::Woken) => 1,
      Some(Event::Closed { .. }) => 2,
      Some(Event::RecvEnded { .. }) => 3,
      Some(Event::Received { .. }) => 4,
      Some(Event::Sent { .. }) => 5,
      Some(Event::Connected { result: Ok(()), .. }) => 6,
      Some(_) => 7,
    }
  }

  /// The bytes of the next event, or nothing if it has none.
  fn shim_received(ring: &mut Ring) -> Option<RxBuf> {
    match ring.next_event() {
      Some(Event::Received { buf, .. }) => Some(buf),
      _ => None,
    }
  }

  /// The memory that the next event gives back, or nothing if it does not.
  fn shim_sent(ring: &mut Ring) -> Option<TxBuf> {
    match ring.next_event() {
      Some(Event::Sent { bytes, .. }) => bytes,
      _ => None,
    }
  }

  /// The connection of the next event, or nothing if it has none.
  fn shim_accepted(ring: &mut Ring) -> Option<Socket> {
    match ring.next_event() {
      Some(Event::Accepted { result: Ok((socket, Some(_))), .. }) => Some(socket),
      _ => None,
    }
  }

  fn shim_waker(ring: &Ring) -> Waker {
    ring.waker()
  }

  fn shim_wake(waker: &Waker) -> bool {
    waker.wake();
    true
  }

  fn shim_waker_drop(waker: Waker) -> bool {
    drop(waker);
    true
  }

  fn shim_stats(ring: &Ring) -> u64 {
    let stats = ring.stats();
    stats.strays.wrapping_add(u64::from(stats.in_kernel))
  }

  /// A ring that has no time to finish, and comes back.
  fn shim_unfinished(ring: Ring) -> Option<Ring> {
    ring.finish(Duration::ZERO).err().map(Unfinished::into_ring)
  }

  /// A ring that is finished, or that is dropped with its error here.
  fn shim_finish(ring: Ring, within: Duration) -> bool {
    ring.finish(within).is_ok()
  }

  fn shim_drop(ring: Ring) -> bool {
    drop(ring);
    true
  }
}

/// A shim with a reachable panic.
#[cfg(feature = "lie")]
#[cfg_attr(not(debug_assertions), no_panic::no_panic)]
#[inline(never)]
fn shim_lie(bytes: &[u8], index: usize) -> u8 {
  bytes[index]
}

/// One end of a stream. The other one is closed at once.
fn socket() -> OwnedFd {
  let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
  let (near, _far) =
    socketpair(AddressFamily::UNIX, SocketType::STREAM, flags, None).expect("a pair of sockets");
  near
}

/// Checks one answer, and counts it.
struct Tally {
  calls: usize,
  wrong: Vec<&'static str>,
}

impl Tally {
  fn expect(&mut self, what: &'static str, right: bool) {
    self.calls += 1;
    if !right {
      self.wrong.push(what);
    }
  }
}

fn call_every_shim(tally: &mut Tally, pool: &LocalSlabPool, ops: u32, sockets: u32) {
  let config = black_box(RingConfig::new(ops, sockets).with_rx(16).with_sq(4));
  let sizes = shim_resolve(&config, black_box(pool)).expect("the numbers fit");
  tally.expect("resolve", sizes.ops() == ops);
  tally.expect("footprint", shim_footprint(&sizes) > 0);

  let mut ring = Ring::new(&config, pool).expect("a ring");
  let mut places = Vec::new();
  for _ in 0..sockets {
    places.extend(shim_adopt(&mut ring, socket()));
  }
  tally.expect("adopt", places.len() == sockets as usize);
  tally.expect("adopt, full", shim_adopt(&mut ring, socket()).is_none());
  tally.expect("refused", shim_refused(&mut ring, socket()).is_some());
  for (&place, token) in places.iter().zip(1..) {
    let place = black_box(place);
    tally.expect("descriptor", shim_descriptor(&ring, place) >= 0);
    tally.expect("close", shim_close(&mut ring, place, token));
    tally.expect("close, again", !shim_close(&mut ring, place, token));
    tally.expect("descriptor, closed", shim_descriptor(&ring, place) < 0);
  }
  tally.expect("turn, with events", shim_turn(&mut ring, Wait::forever()));
  for _ in &places {
    tally.expect("next event, closed", shim_next_event(&mut ring) == 2);
  }
  tally.expect("next event, none", shim_next_event(&mut ring) == 0);

  let waker = shim_waker(&ring);
  tally.expect("wake", shim_wake(&waker));
  tally.expect("turn, woken", shim_turn(&mut ring, Wait::forever()));
  tally.expect("next event, woken", shim_next_event(&mut ring) == 1);
  let limit = Duration::from_millis(1);
  for wait in [Wait::now(), Wait::up_to(limit), Wait::batch(30, limit)] {
    tally.expect("turn", shim_turn(&mut ring, black_box(wait)));
    tally.expect("next event", shim_next_event(&mut ring) == 0);
  }
  tally.expect("stats", shim_stats(&ring) == 1);
  let ring = shim_unfinished(ring).expect("the ring's own poll is in the kernel");
  tally.expect("finish", shim_finish(ring, Duration::from_secs(1)));
  tally.expect("drop of a waker", shim_waker_drop(waker));

  let mut ring = Ring::new(&config, pool).expect("another ring");
  shim_adopt(&mut ring, socket());
  shim_turn(&mut ring, Wait::now());
  tally.expect("drop", shim_drop(ring));
}

/// The way of a connection: it is accepted, brings bytes, and is closed.
fn call_every_receiving_shim(tally: &mut Tally, pool: &LocalSlabPool) {
  let class = black_box(pool.classes().next().expect("a class").0);
  let config = RingConfig::new(4, 2).with_rx(4);
  let mut ring = Ring::new(&config, pool).expect("a ring");
  let listener = TcpListener::bind("127.0.0.1:0").expect("a listener");
  let address = listener.local_addr().expect("its address");
  let listener = shim_adopt(&mut ring, listener.into()).expect("a place");
  let listener = black_box(listener);
  tally.expect("accept", shim_accept(&mut ring, listener, 1).is_some());
  tally.expect(
    "accept, full",
    shim_accept(&mut ring, listener, 2).is_none(),
  );
  let peer = TcpStream::connect(address).expect("a connection");
  tally.expect("turn, accepted", shim_turn(&mut ring, Wait::forever()));
  let socket = shim_accepted(&mut ring).expect("the connection");
  let socket = black_box(socket);

  let op = shim_recv(&mut ring, socket, class, 3);
  tally.expect("recv", op.is_some());
  tally.expect(
    "recv, again",
    shim_recv(&mut ring, socket, class, 4).is_none(),
  );
  for round in 0..3 {
    write(&peer, b"some bytes").expect("room for them");
    tally.expect("turn, received", shim_turn(&mut ring, Wait::forever()));
    if round == 2 {
      tally.expect("next event, bytes", shim_next_event(&mut ring) == 4);
      break;
    }
    let mut buf = shim_received(&mut ring).expect("the bytes");
    tally.expect("data", shim_data(&buf) == 10);
    tally.expect("data, writable", shim_data_mut(&mut buf) == 10);
    if round == 0 {
      tally.expect("recycle", shim_recycle(&mut ring, buf));
    } else {
      let lease = shim_into_lease(buf);
      tally.expect("into lease", lease.data() == [0; 10]);
    }
  }
  let op = black_box(op.expect("the receive"));
  tally.expect("cancel", shim_cancel(&mut ring, op));
  tally.expect("turn, cancelled", shim_turn(&mut ring, Wait::forever()));
  tally.expect("next event, ended", shim_next_event(&mut ring) == 3);
  tally.expect("cancel, over", !shim_cancel(&mut ring, op));
  tally.expect(
    "finish, received",
    shim_finish(ring, Duration::from_secs(1)),
  );
}

/// The way of a client: it connects, sends whatever there is to send, and shuts
/// the connection down.
fn call_every_sending_shim(tally: &mut Tally, pool: &LocalSlabPool) {
  let class = black_box(pool.classes().next().expect("a class").0);
  let config = RingConfig::new(4, 2).with_rx(4);
  let mut ring = Ring::new(&config, pool).expect("a ring");
  let listener = TcpListener::bind("127.0.0.1:0").expect("a listener");
  let address = black_box(listener.local_addr().expect("its address"));
  let flags = SocketFlags::CLOEXEC;
  let near = socket_with(AddressFamily::INET, SocketType::STREAM, flags, None);
  let socket = shim_adopt(&mut ring, near.expect("a socket")).expect("a place");
  let socket = black_box(socket);
  let connect = shim_connect(&mut ring, socket, address, 1);
  tally.expect("connect", connect.is_some());
  tally.expect("turn, connected", shim_turn(&mut ring, Wait::forever()));
  tally.expect("next event, connected", shim_next_event(&mut ring) == 6);
  let (peer, _) = listener.accept().expect("the connection");

  let mut lease = pool.checkout_slot(class).expect("a slot");
  lease
    .extend_from_slice(b"some bytes")
    .expect("room for them");
  let lease = black_box(TxBuf::from(lease));
  tally.expect("tx data", shim_tx_data(&lease) == 10);
  tally.expect("send", shim_send(&mut ring, socket, lease, 2).is_some());
  let vec = || black_box(TxBuf::from(b"and more".to_vec()));
  tally.expect(
    "send, again",
    shim_send(&mut ring, socket, vec(), 3).is_none(),
  );
  let refused = shim_send_refused(&mut ring, socket, vec());
  tally.expect("send, refused", refused.is_some());
  tally.expect("turn, sent", shim_turn(&mut ring, Wait::forever()));
  let lease = shim_sent(&mut ring);
  tally.expect("sent", matches!(lease, Some(TxBuf::Lease(_))));
  tally.expect(
    "send, a vector",
    shim_send(&mut ring, socket, vec(), 4).is_some(),
  );
  tally.expect("turn, sent", shim_turn(&mut ring, Wait::forever()));
  tally.expect("next event, sent", shim_next_event(&mut ring) == 5);

  let mut lease = pool.checkout_slot(class).expect("a slot");
  lease.extend_from_slice(b"for many").expect("room for them");
  let message = lease.into_shared().expect("a lease of a slot");
  let reader = black_box(TxBuf::from(message.clone()));
  tally.expect("tx data, shared", shim_tx_data(&reader) == 8);
  let send = shim_send(&mut ring, socket, reader, 8);
  tally.expect("send, shared", send.is_some());
  tally.expect("turn, sent", shim_turn(&mut ring, Wait::forever()));
  let reader = shim_sent(&mut ring);
  tally.expect("sent, shared", matches!(reader, Some(TxBuf::Shared(_))));

  tally.expect("recv", shim_recv(&mut ring, socket, class, 5).is_some());
  write(&peer, b"back").expect("room for them");
  tally.expect("turn, received", shim_turn(&mut ring, Wait::forever()));
  let buf = shim_received(&mut ring).expect("the bytes");
  let buf = black_box(TxBuf::from(buf));
  tally.expect(
    "send, a buffer",
    shim_send(&mut ring, socket, buf, 6).is_some(),
  );
  tally.expect("turn, sent", shim_turn(&mut ring, Wait::forever()));
  tally.expect("sent, a buffer", shim_sent(&mut ring).is_none());
  let how = black_box(Shutdown::Both);
  tally.expect("shutdown", shim_shutdown(&mut ring, socket, how));
  // A send that is in the ring when that goes.
  tally.expect("send", shim_send(&mut ring, socket, vec(), 7).is_some());
  tally.expect("drop, with a send", shim_drop(ring));
}

fn main() -> ExitCode {
  if std::env::args().nth(1).as_deref() == Some("--list") {
    for name in SHIMS {
      println!("{name}");
    }
    return ExitCode::SUCCESS;
  }

  #[cfg(feature = "lie")]
  black_box(shim_lie(black_box(b"x"), black_box(0)));

  let pool = LocalSlabPool::new(PoolConfig::new()).expect("a pool");
  let mut tally = Tally {
    calls: 0,
    wrong: Vec::new(),
  };
  for ops in [1, 2, 100] {
    for sockets in [1, 7] {
      call_every_shim(&mut tally, &pool, ops, sockets);
    }
  }
  call_every_receiving_shim(&mut tally, &pool);
  call_every_sending_shim(&mut tally, &pool);
  println!("{} calls, {} wrong", tally.calls, tally.wrong.len());
  if tally.wrong.is_empty() {
    ExitCode::SUCCESS
  } else {
    println!("wrong: {}", tally.wrong.join(", "));
    ExitCode::FAILURE
  }
}
