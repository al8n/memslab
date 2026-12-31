//! The public ring, over the kernel of this machine.

#![cfg(not(any(miri, memslab_msan)))]

use std::{
  collections::VecDeque,
  io::{Read, Write},
  net::{TcpListener, TcpStream},
  os::fd::{AsRawFd, OwnedFd},
  os::unix::net::UnixStream,
  thread,
  time::Instant,
};

use memslab::{ClassSpec, PoolConfig};
use rustix::{
  io::{Errno, read},
  net::{AddressFamily, SocketFlags, SocketType, socket_with, socketpair},
};

use super::*;

fn ring(ops: u32, sockets: u32) -> Ring {
  Ring::new(&RingConfig::new(ops, sockets), &pool(16)).unwrap()
}

/// A pool with one size class.
fn pool(slots: u16) -> LocalSlabPool {
  let config = PoolConfig::new().with_classes(&[ClassSpec::at_least(1, slots)]);
  LocalSlabPool::new(config).unwrap()
}

fn class(pool: &LocalSlabPool) -> SizeClass {
  pool.classes().next().unwrap().0
}

/// Waits for the next event.
fn next(ring: &mut Ring) -> Event {
  loop {
    if let Some(event) = ring.next_event() {
      return event;
    }
    ring.turn(Wait::forever()).unwrap();
  }
}

fn stream() -> (OwnedFd, OwnedFd) {
  let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
  socketpair(AddressFamily::UNIX, SocketType::STREAM, flags, None).unwrap()
}

/// Whether the other end is gone.
fn at_end(fd: &OwnedFd) -> bool {
  match read(fd, &mut [0; 1]) {
    Ok(0) => true,
    Err(Errno::AGAIN) => false,
    other => panic!("not what an empty stream answers: {other:?}"),
  }
}

const SECOND: Duration = Duration::from_secs(1);

#[test]
fn a_ring_belongs_to_its_thread_and_a_waker_does_not() {
  fn anywhere<T: Send + Sync + Clone + 'static>(_: &T) {}
  anywhere(&ring(1, 1).waker());

  trait AmbiguousIfSend<A> {
    fn check() {}
  }
  impl<T: ?Sized> AmbiguousIfSend<()> for T {}
  impl<T: ?Sized + Send> AmbiguousIfSend<u8> for T {}
  // This compiles only while one of the two applies.
  <Ring as AmbiguousIfSend<_>>::check();
}

#[test]
fn a_waker_ends_the_wait_of_another_thread() {
  let mut ring = ring(4, 1);
  for _ in 0..3 {
    let waker = ring.waker();
    let thread = thread::spawn(move || {
      thread::sleep(Duration::from_millis(20));
      waker.wake();
    });
    loop {
      ring.turn(Wait::forever()).unwrap();
      if let Some(event) = ring.next_event() {
        assert!(matches!(event, Event::Woken));
        break;
      }
    }
    thread.join().unwrap();
  }
}

#[test]
fn a_wait_ends_when_its_time_is_up() {
  let mut ring = ring(4, 1);
  let start = Instant::now();
  while start.elapsed() < Duration::from_millis(50) {
    ring.turn(Wait::up_to(Duration::from_millis(50))).unwrap();
    assert!(ring.next_event().is_none());
  }
  ring.turn(Wait::now()).unwrap();
}

#[test]
fn a_socket_is_adopted_and_closed() {
  let mut ring = ring(4, 1);
  let (near, far) = stream();
  let number = near.as_raw_fd();
  let socket = ring.adopt(near).unwrap();
  let fd = ring.descriptor(socket).unwrap();
  assert_eq!(fd.as_raw_fd(), number);

  let (other, _far) = stream();
  let refused = ring.adopt(other).unwrap_err();
  assert_eq!(refused.error(), SubmitError::Full);
  assert_eq!(refused.to_string(), "the ring is full");
  let other = refused.into_inner();

  ring.close(socket, 7).unwrap();
  assert!(at_end(&far));
  assert!(ring.descriptor(socket).is_none());
  assert_eq!(ring.close(socket, 8), Err(UnknownSocket));
  ring.turn(Wait::forever()).unwrap();
  assert!(matches!(
    ring.next_event(),
    Some(Event::Closed { token: 7 })
  ));
  assert!(ring.next_event().is_none());
  assert_ne!(ring.adopt(other).unwrap(), socket);
}

/// A handle from another ring is refused, also where it would name something.
#[test]
fn a_handle_names_nothing_in_another_ring() {
  let mut rings = [ring(1, 1), ring(1, 1)];
  let sockets = [0, 1].map(|which| rings[which].adopt(stream().0).unwrap());
  assert_eq!(sockets[0].key, sockets[1].key);
  assert!(rings[0].descriptor(sockets[1]).is_none());
  assert_eq!(rings[0].close(sockets[1], 0), Err(UnknownSocket));
  let class = class(&pool(1));
  let unknown = Err(SubmitError::UnknownSocket);
  assert_eq!(rings[0].recv(sockets[1], class, 0), unknown);
  assert_eq!(rings[0].accept(sockets[1], 0), unknown);
  assert!(rings[0].descriptor(sockets[0]).is_some());
  let op = OpId {
    ring: sockets[1].ring,
    key: sockets[1].key,
  };
  assert!(!rings[0].cancel(op) && !rings[1].cancel(op));
}

/// A connection from the accept to the end, over TCP.
#[test]
fn a_server_accepts_and_receives() {
  let pool = pool(4);
  let class = class(&pool);
  let mut ring = Ring::new(&RingConfig::new(8, 4).with_rx(2), &pool).unwrap();
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let address = listener.local_addr().unwrap();
  let listener = ring.adopt(listener.into()).unwrap();
  let accept = ring.accept(listener, 1).unwrap();
  let mut peer = TcpStream::connect(address).unwrap();
  let Event::Accepted { token: 1, result } = next(&mut ring) else {
    panic!("not a connection");
  };
  let (socket, from) = result.unwrap();
  assert_eq!(from, Some(peer.local_addr().unwrap()));
  assert!(!ring.cancel(accept), "it is over");

  let receive = ring.recv(socket, class, 2).unwrap();
  let refused = ring.recv(socket, class, 3).unwrap_err();
  assert_eq!(refused, SubmitError::RecvInFlight);
  let mut got = Vec::new();
  for part in ["some bytes", ", and more", ", and the rest"] {
    peer.write_all(part.as_bytes()).unwrap();
    let Event::Received { token: 2, mut buf } = next(&mut ring) else {
      panic!("not bytes");
    };
    buf.data_mut().make_ascii_uppercase();
    got.extend_from_slice(buf.data());
    ring.recycle(buf);
  }
  assert_eq!(got, b"SOME BYTES, AND MORE, AND THE REST");
  peer.write_all(b"kept").unwrap();
  let Event::Received { buf, .. } = next(&mut ring) else {
    panic!("not bytes");
  };
  let kept = buf.into_lease();
  drop(peer);
  let ended = next(&mut ring);
  let eof = RecvEnd::Eof;
  assert!(matches!(ended, Event::RecvEnded { token: 2, why } if why == eof));
  assert!(!ring.cancel(receive), "it is over");
  let stats = ring.stats();
  assert_eq!((stats.waiting, stats.doubtful, stats.strays), (0, 0, 0));
  ring.finish(SECOND).unwrap();
  // The lease outlives the ring, and everything else is back.
  assert_eq!(kept.data(), b"kept");
  assert_eq!(pool.stats(class).unwrap().free(), 3);
}

#[test]
fn a_class_that_the_pool_does_not_have_is_refused() {
  let classes = [ClassSpec::at_least(1, 1), ClassSpec::at_least(8192, 1)];
  let larger = LocalSlabPool::new(PoolConfig::new().with_classes(&classes)).unwrap();
  let (second, _) = larger.classes().nth(1).unwrap();
  let mut ring = ring(1, 1);
  let (near, _far) = stream();
  let socket = ring.adopt(near).unwrap();
  let refused = ring.recv(socket, second, 0).unwrap_err();
  assert_eq!(refused, SubmitError::UnknownClass);
}

/// A buffer that another ring has received goes back to its own pool.
#[test]
fn a_buffer_from_another_ring_is_not_lent() {
  let pools = [pool(3), pool(3)];
  let mut rings =
    [0, 1].map(|which| Ring::new(&RingConfig::new(1, 1).with_rx(2), &pools[which]).unwrap());
  let (near, mut far) = UnixStream::pair().unwrap();
  let socket = rings[0].adopt(near.into()).unwrap();
  rings[0].recv(socket, class(&pools[0]), 0).unwrap();
  far.write_all(b"x").unwrap();
  let Event::Received { buf, .. } = next(&mut rings[0]) else {
    panic!("not bytes");
  };
  rings[1].turn(Wait::now()).unwrap();
  let free = |which: usize| {
    let pool: &LocalSlabPool = &pools[which];
    pool.stats(class(pool)).unwrap().free()
  };
  assert_eq!([free(0), free(1)], [1, 1]);
  rings[1].recycle(buf);
  assert_eq!([free(0), free(1)], [2, 1]);
  assert_eq!([rings[0].stats().lent, rings[1].stats().lent], [1, 2]);
}

/// The byte `at` of what connection `number` sends.
fn byte(number: usize, at: usize) -> u8 {
  (at * 31 + at / 256 * 7 + number * 101) as u8
}

/// Another thread sends as fast as it can, over more connections than there are
/// buffers, while some buffers are kept for a while. Every byte arrives in its
/// place, no buffer changes while somebody has it, and every end is found. Every
/// second connection is TCP, and the others are Unix sockets.
#[test]
fn everything_arrives_while_buffers_are_scarce() {
  const PEERS: usize = 24;
  const EACH: usize = 60_000;
  let pool = pool(6);
  let class = class(&pool);
  let config = RingConfig::new(2 * PEERS as u32, PEERS as u32).with_rx(4);
  let mut ring = Ring::new(&config, &pool).unwrap();
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let mut peers = Vec::new();
  for number in 0..PEERS {
    let (near, far): (OwnedFd, Box<dyn Write + Send>) = if number % 2 == 0 {
      let (near, far) = UnixStream::pair().unwrap();
      (near.into(), Box::new(far))
    } else {
      let far = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
      (listener.accept().unwrap().0.into(), Box::new(far))
    };
    let socket = ring.adopt(near).unwrap();
    ring.recv(socket, class, number as u64).unwrap();
    peers.push(far);
  }
  let sender = thread::spawn(move || {
    let (mut sent, mut round) = ([0; PEERS], 0);
    while sent.iter().any(|&sent| sent < EACH) {
      for (number, peer) in peers.iter_mut().enumerate() {
        let len = (1 + (round * 977 + number * 131) % 9000).min(EACH - sent[number]);
        let bytes: Vec<u8> = (sent[number]..sent[number] + len)
          .map(|at| byte(number, at))
          .collect();
        peer.write_all(&bytes).unwrap();
        sent[number] += len;
      }
      round += 1;
    }
  });

  let (mut got, mut ended) = ([0; PEERS], 0);
  let mut held: VecDeque<(usize, usize, RxBuf)> = VecDeque::new();
  let right = |number: usize, from: usize, buf: &RxBuf| {
    let mut places = (from..).zip(buf.data());
    places.all(|(at, &found)| found == byte(number, at))
  };
  let mut most_waiting = 0;
  while ended < PEERS {
    match next(&mut ring) {
      Event::Received { token, buf } => {
        let number = token as usize;
        assert!(right(number, got[number], &buf), "bytes in a wrong place");
        let from = got[number];
        got[number] += buf.data().len();
        held.push_back((number, from, buf));
      }
      Event::RecvEnded { why, .. } => {
        assert_eq!(why, RecvEnd::Eof);
        ended += 1;
      }
      other => panic!("nobody has asked for that: {other:?}"),
    }
    most_waiting = most_waiting.max(ring.stats().waiting);
    while held.len() > 3 {
      let (number, from, buf) = held.pop_front().unwrap();
      assert!(right(number, from, &buf), "a buffer has changed");
      match from % 3 {
        0 => drop(buf),
        1 => drop(buf.into_lease()),
        _ => ring.recycle(buf),
      }
    }
  }
  sender.join().unwrap();
  assert_eq!(got, [EACH; PEERS]);
  assert!(most_waiting > 0, "the buffers were not scarce");
  let stats = ring.stats();
  assert_eq!((stats.strays, stats.doubtful, stats.waiting), (0, 0, 0));
  held.clear();
  ring.finish(SECOND).unwrap();
  assert_eq!(pool.stats(class).unwrap().free(), 6);
}

/// A server that sends back what comes, and a client that sends and reads at the
/// same time, much more than a socket holds. Once the server makes the connection,
/// and once the client does.
#[test]
fn everything_comes_back() {
  const LEN: usize = 5_000_000;
  let pool = pool(8);
  let class = class(&pool);
  let config = RingConfig::new(4, 2).with_rx(4);
  let mut ring = Ring::new(&config, &pool).unwrap();
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let address = listener.local_addr().unwrap();
  for connects in [false, true] {
    let client = if connects {
      let flags = SocketFlags::CLOEXEC;
      let near = socket_with(AddressFamily::INET, SocketType::STREAM, flags, None).unwrap();
      let socket = ring.adopt(near).unwrap();
      ring.connect(socket, address, 0).unwrap();
      let connected = next(&mut ring);
      assert!(
        matches!(connected, Event::Connected { result: Ok(()), .. }),
        "{connected:?}"
      );
      (socket, listener.accept().unwrap().0)
    } else {
      let far = TcpStream::connect(address).unwrap();
      (
        ring.adopt(listener.accept().unwrap().0.into()).unwrap(),
        far,
      )
    };
    let (socket, far) = client;
    let writer = thread::spawn({
      let mut far = far.try_clone().unwrap();
      move || {
        let bytes: Vec<u8> = (0..LEN).map(|at| byte(1, at)).collect();
        far.write_all(&bytes).unwrap();
        far.shutdown(Shutdown::Write).unwrap();
      }
    });
    let reader = thread::spawn({
      let mut far = far;
      move || {
        let mut bytes = Vec::new();
        far.read_to_end(&mut bytes).unwrap();
        bytes
      }
    });

    ring.recv(socket, class, 1).unwrap();
    let (mut waiting, mut sends, mut ended) = (VecDeque::new(), false, false);
    while !(ended && waiting.is_empty() && !sends) {
      match next(&mut ring) {
        Event::Received { buf, .. } => waiting.push_back(buf),
        Event::RecvEnded { why, .. } => {
          assert_eq!(why, RecvEnd::Eof);
          ended = true;
        }
        Event::Sent {
          sent,
          failed: None,
          bytes: None,
          ..
        } => {
          assert!(sent > 0);
          sends = false;
        }
        other => panic!("nobody has asked for that: {other:?}"),
      }
      if !sends && let Some(buf) = waiting.pop_front() {
        ring.send(socket, buf, 2).unwrap();
        sends = true;
      }
    }
    ring.shutdown(socket, Shutdown::Write).unwrap();
    writer.join().unwrap();
    let back = reader.join().unwrap();
    assert!(back.len() == LEN && back.iter().enumerate().all(|(at, it)| *it == byte(1, at)));
    ring.close(socket, 3).unwrap();
    assert!(matches!(next(&mut ring), Event::Closed { token: 3 }));
  }
  let stats = ring.stats();
  assert_eq!((stats.strays, stats.doubtful, stats.waiting), (0, 0, 0));
  ring.finish(SECOND).unwrap();
  assert_eq!(pool.stats(class).unwrap().free(), 8);
}

/// One message goes to eight connections at once, in more than one entry each, while
/// this side reads it too.
#[test]
fn one_message_goes_to_many() {
  const LEN: usize = 1_000_000;
  let config = PoolConfig::new().with_classes(&[ClassSpec::at_least(LEN as u32, 2)]);
  let pool = LocalSlabPool::new(config).unwrap();
  let class = class(&pool);
  let mut lease = pool.checkout_slot(class).unwrap();
  let bytes: Vec<u8> = (0..LEN).map(|at| byte(1, at)).collect();
  lease.extend_from_slice(&bytes).unwrap();
  let message = lease.into_shared().unwrap();

  let mut ring = Ring::new(&RingConfig::new(8, 8).with_rx(1), &pool).unwrap();
  let mut fars = Vec::new();
  for token in 0..8 {
    let (near, mut far) = UnixStream::pair().unwrap();
    let socket = ring.adopt(near.into()).unwrap();
    ring.send(socket, message.clone(), token).unwrap();
    fars.push(thread::spawn(move || {
      let mut got = vec![0; LEN];
      far.read_exact(&mut got).unwrap();
      got
    }));
  }
  for _ in 0..8 {
    let Event::Sent {
      sent: LEN,
      failed: None,
      bytes: Some(TxBuf::Shared(reader)),
      ..
    } = next(&mut ring)
    else {
      panic!("not a reader of the message");
    };
    assert_eq!(reader.data().as_ptr(), message.data().as_ptr());
    assert!(message.data() == bytes);
  }
  for far in fars {
    assert!(far.join().unwrap() == bytes);
  }
  ring.finish(SECOND).unwrap();
  assert_eq!(pool.stats(class).unwrap().free(), 1);
  drop(message);
  assert_eq!(pool.stats(class).unwrap().free(), 2);
}

/// A send gives its bytes back, unless they lie in a buffer that has come in. A
/// refusal gives everything back.
#[test]
fn what_is_sent_comes_back() {
  let pool = pool(4);
  let class = class(&pool);
  let config = RingConfig::new(2, 2).with_rx(2);
  let mut ring = Ring::new(&config, &pool).unwrap();
  let (near, mut far) = UnixStream::pair().unwrap();
  let socket = ring.adopt(near.into()).unwrap();
  let mut lease = pool.checkout_slot(class).unwrap();
  lease.extend_from_slice(b"lease").unwrap();
  ring.send(socket, lease, 1).unwrap();
  let refused = ring.send(socket, vec![7; 3], 2).unwrap_err();
  assert_eq!(refused.error(), SubmitError::SendInFlight);
  let TxBuf::Vec(vec) = refused.into_inner() else {
    panic!("not the vector");
  };
  let Event::Sent {
    token: 1,
    sent: 5,
    failed: None,
    bytes: Some(TxBuf::Lease(lease)),
  } = next(&mut ring)
  else {
    panic!("not the lease");
  };
  assert_eq!(lease.data(), b"lease");
  drop(lease);
  ring.send(socket, vec, 3).unwrap();
  assert!(matches!(
    next(&mut ring),
    Event::Sent { bytes: Some(TxBuf::Vec(vec)), .. } if vec == [7; 3]
  ));

  ring.recv(socket, class, 4).unwrap();
  far.write_all(b"back").unwrap();
  let Event::Received { buf, .. } = next(&mut ring) else {
    panic!("not bytes");
  };
  let lent = ring.stats().lent;
  ring.send(socket, buf, 5).unwrap();
  while !matches!(
    next(&mut ring),
    Event::Sent {
      token: 5,
      bytes: None,
      ..
    }
  ) {}
  // The kernel has the buffer again.
  assert!(ring.stats().lent >= lent);
  let mut got = [0; 12];
  far.read_exact(&mut got).unwrap();
  assert_eq!(&got, b"lease\x07\x07\x07back");

  let other = Ring::new(&config, &pool).unwrap();
  drop(ring);
  let mut ring = other;
  let refused = ring.send(socket, vec![1], 6).unwrap_err();
  assert_eq!(refused.error(), SubmitError::UnknownSocket);
  assert_eq!(
    ring.connect(socket, "127.0.0.1:1".parse().unwrap(), 7),
    Err(SubmitError::UnknownSocket)
  );
  assert_eq!(
    ring.shutdown(socket, Shutdown::Both),
    Err(ShutdownError::UnknownSocket)
  );
}

#[test]
fn a_finished_ring_leaves_nothing_in_the_kernel() {
  let mut ring = ring(4, 2);
  let (near, far) = stream();
  ring.adopt(near).unwrap();
  let waker = ring.waker();
  ring.turn(Wait::now()).unwrap();
  let stats = ring.stats();
  assert_eq!((stats.in_kernel, stats.strays), (1, 0));
  ring.finish(SECOND).unwrap();
  assert!(at_end(&far));
  // Nobody listens any more.
  waker.wake();
}

#[test]
fn a_dropped_ring_does_not_wait_for_long() {
  let mut ring = ring(4, 2);
  ring.turn(Wait::now()).unwrap();
  let start = Instant::now();
  drop(ring);
  assert!(start.elapsed() < SECOND);
}

#[test]
fn a_ring_that_cannot_be_says_why() {
  let pool = LocalSlabPool::new(PoolConfig::new()).unwrap();
  let refused = Ring::new(&RingConfig::new(0, 1), &pool).unwrap_err();
  assert_eq!(refused, SetupError::Config(crate::RingConfigError::NoOps));
}

/// Many rings, one after another and side by side. Each one's memory and
/// descriptors go with it.
#[test]
fn rings_come_and_go() {
  let open = || std::fs::read_dir("/proc/self/fd").unwrap().count();
  let mut ring_numbers = Vec::new();
  for _ in 0..50 {
    let mut rings = [ring(16, 4), ring(16, 4)];
    for ring in &mut rings {
      ring.adopt(stream().0).unwrap();
      ring.turn(Wait::now()).unwrap();
      ring_numbers.push(ring.number);
    }
  }
  ring_numbers.sort_unstable();
  ring_numbers.dedup();
  assert_eq!(ring_numbers.len(), 100);
  // Other tests of this process open and close descriptors at the same time.
  assert!(open() < 300);
}

#[test]
fn ring_unfinished_and_rxbuf_are_neither_send_nor_sync() {
  trait AmbiguousIfSend<A> {
    fn check() {}
  }
  impl<T: ?Sized> AmbiguousIfSend<()> for T {}
  impl<T: ?Sized + Send> AmbiguousIfSend<u8> for T {}
  trait AmbiguousIfSync<A> {
    fn check() {}
  }
  impl<T: ?Sized> AmbiguousIfSync<()> for T {}
  impl<T: ?Sized + Sync> AmbiguousIfSync<u16> for T {}

  <Ring as AmbiguousIfSend<_>>::check();
  <Ring as AmbiguousIfSync<_>>::check();
  <Unfinished as AmbiguousIfSend<_>>::check();
  <Unfinished as AmbiguousIfSync<_>>::check();
  <RxBuf as AmbiguousIfSend<_>>::check();
  <RxBuf as AmbiguousIfSync<_>>::check();
}

#[test]
fn finish_returns_unfinished_when_time_is_zero_and_can_finish_later() {
  let mut ring = ring(4, 2);
  ring.turn(Wait::now()).unwrap();
  let unfinished = ring.finish(Duration::ZERO).unwrap_err();
  let count = unfinished.in_kernel();
  assert!(count >= 1);
  assert_eq!(
    unfinished.to_string(),
    format!("the kernel still has {count} entries of the ring")
  );
  let ring = unfinished.into_ring();
  ring.finish(SECOND).unwrap();

  // Dropping `Unfinished` finishes the ring within its drop patience.
  let mut second = self::ring(4, 2);
  second.turn(Wait::now()).unwrap();
  let start = Instant::now();
  let unfinished = second.finish(Duration::ZERO).unwrap_err();
  drop(unfinished);
  assert!(start.elapsed() < SECOND);
}

/// A failed or cancelled send of an `RxBuf` still recycles it and returns
/// `bytes: None`. Sending an `RxBuf` received by another ring returns the slot
/// to its own pool rather than lending it to the sending ring.
#[test]
fn failed_and_cross_ring_sends_of_received_buffers_recycle_safely() {
  let pool = pool(4);
  let class = class(&pool);
  let config = RingConfig::new(4, 2).with_rx(2);
  let mut ring = Ring::new(&config, &pool).unwrap();
  let (near, mut far) = UnixStream::pair().unwrap();
  let socket = ring.adopt(near.into()).unwrap();
  ring.recv(socket, class, 1).unwrap();

  // Cancelled before turn: `bytes: None`, slot recycled cleanly.
  far.write_all(b"cancel-me").unwrap();
  let Event::Received { buf, .. } = next(&mut ring) else {
    panic!("not bytes");
  };
  let op = ring.send(socket, buf, 2).unwrap();
  assert!(ring.cancel(op));
  assert!(matches!(
    next(&mut ring),
    Event::Sent {
      token: 2,
      sent: 0,
      failed: Some(_),
      bytes: None,
    }
  ));
  assert_eq!(
    usize::from(pool.stats(class).unwrap().free()) + ring.stats().lent as usize,
    4
  );

  // Failed on EPIPE (peer closed): `bytes: None`, slot recycled cleanly.
  far.write_all(b"epipe-me").unwrap();
  let Event::Received { buf, .. } = next(&mut ring) else {
    panic!("not bytes");
  };
  drop(far);
  assert!(matches!(
    next(&mut ring),
    Event::RecvEnded {
      token: 1,
      why: RecvEnd::Eof,
    }
  ));
  ring.send(socket, buf, 3).unwrap();
  assert!(matches!(
    next(&mut ring),
    Event::Sent {
      token: 3,
      sent: 0,
      failed: Some(_),
      bytes: None,
    }
  ));
  assert_eq!(
    usize::from(pool.stats(class).unwrap().free()) + ring.stats().lent as usize,
    4
  );
  ring.finish(SECOND).unwrap();
  assert_eq!(pool.stats(class).unwrap().free(), 4);

  // Cross-ring send of `RxBuf`: `rings[1]` has room for a 2nd lent buffer (`rx = 2`,
  // pool of 1 slot), so only the ring-id check prevents cross-lending `pools[0]`'s slot
  // into `rings[1]`'s buffer ring.
  let pools = [self::pool(3), self::pool(1)];
  let mut rings =
    [0, 1].map(|which| Ring::new(&RingConfig::new(4, 2).with_rx(2), &pools[which]).unwrap());
  let (near0, mut far0) = UnixStream::pair().unwrap();
  let s0 = rings[0].adopt(near0.into()).unwrap();
  rings[0].recv(s0, self::class(&pools[0]), 1).unwrap();
  far0.write_all(b"from0").unwrap();
  let Event::Received { buf, .. } = next(&mut rings[0]) else {
    panic!("not bytes");
  };
  let (near1, mut far1) = UnixStream::pair().unwrap();
  let s1 = rings[1].adopt(near1.into()).unwrap();
  rings[1].turn(Wait::now()).unwrap();
  let free0_before = pools[0].stats(self::class(&pools[0])).unwrap().free();
  let lent1_before = rings[1].stats().lent;
  rings[1].send(s1, buf, 2).unwrap();
  assert!(matches!(
    next(&mut rings[1]),
    Event::Sent {
      token: 2,
      sent: 5,
      failed: None,
      bytes: None,
    }
  ));
  let mut got = [0; 5];
  far1.read_exact(&mut got).unwrap();
  assert_eq!(&got, b"from0");
  assert_eq!(
    pools[0].stats(self::class(&pools[0])).unwrap().free(),
    free0_before + 1
  );
  assert_eq!(rings[1].stats().lent, lent1_before);
  for ring in rings {
    ring.finish(SECOND).unwrap();
  }
}

/// One `Ring` receiving concurrently into two different size classes of its pool.
#[test]
fn ring_receives_into_multiple_size_classes() {
  let classes = [ClassSpec::new(4096, 2), ClassSpec::new(16_384, 2)];
  let pool = LocalSlabPool::new(PoolConfig::new().with_classes(&classes)).unwrap();
  let (c0, c1) = (
    pool.classes().next().unwrap().0,
    pool.classes().nth(1).unwrap().0,
  );
  let mut ring = Ring::new(&RingConfig::new(8, 4).with_rx(2), &pool).unwrap();
  let (near0, mut far0) = UnixStream::pair().unwrap();
  let (near1, mut far1) = UnixStream::pair().unwrap();
  let s0 = ring.adopt(near0.into()).unwrap();
  let s1 = ring.adopt(near1.into()).unwrap();
  ring.recv(s0, c0, 1).unwrap();
  ring.recv(s1, c1, 2).unwrap();

  let big = vec![0x5A; 10_000];
  far0.write_all(b"small").unwrap();
  far1.write_all(&big).unwrap();
  let (mut got0, mut got1) = (Vec::new(), Vec::new());
  let mut big_cap = 0;
  while got0.len() < 5 || got1.len() < big.len() {
    match next(&mut ring) {
      Event::Received { token: 1, buf } => {
        got0.extend_from_slice(buf.data());
        let lease = buf.into_lease();
        assert_eq!(lease.capacity(), 4096);
      }
      Event::Received { token: 2, buf } => {
        got1.extend_from_slice(buf.data());
        let lease = buf.into_lease();
        big_cap = lease.capacity();
      }
      other => panic!("unexpected event: {other:?}"),
    }
  }
  assert_eq!(got0, b"small");
  assert_eq!(got1, big);
  assert_eq!(big_cap, 16_384);
  ring.finish(SECOND).unwrap();
  assert_eq!(
    (
      pool.stats(c0).unwrap().free(),
      pool.stats(c1).unwrap().free()
    ),
    (2, 2)
  );
}

/// IPv6 `connect` and `accept` end-to-end on the real kernel (skipped on minimal
/// kernels built without `CONFIG_IPV6`).
#[test]
fn ipv6_connect_and_accept_round_trip() {
  use core::net::Ipv6Addr;

  let Ok(listener) = TcpListener::bind("[::1]:0") else {
    return;
  };
  let address = listener.local_addr().unwrap();
  let pool = pool(4);
  let class = class(&pool);
  let mut ring = Ring::new(&RingConfig::new(8, 4).with_rx(2), &pool).unwrap();
  let listener = ring.adopt(listener.into()).unwrap();
  ring.accept(listener, 1).unwrap();

  let flags = SocketFlags::CLOEXEC;
  let client_fd = socket_with(AddressFamily::INET6, SocketType::STREAM, flags, None).unwrap();
  let client = ring.adopt(client_fd).unwrap();
  ring.connect(client, address, 2).unwrap();

  let mut server = None;
  let mut connected = false;
  while server.is_none() || !connected {
    match next(&mut ring) {
      Event::Accepted { token: 1, result } => {
        let (sock, peer) = result.unwrap();
        let Some(SocketAddr::V6(peer)) = peer else {
          panic!("expected IPv6 peer address, got {peer:?}");
        };
        assert_eq!(*peer.ip(), Ipv6Addr::LOCALHOST);
        assert_ne!(peer.port(), 0);
        server = Some(sock);
      }
      Event::Connected {
        token: 2,
        result: Ok(()),
      } => connected = true,
      other => panic!("unexpected event: {other:?}"),
    }
  }
  let server = server.unwrap();
  ring.recv(server, class, 3).unwrap();
  ring.send(client, b"ipv6-ok".to_vec(), 4).unwrap();

  let mut got = Vec::new();
  let mut sent_done = false;
  while got.len() < 7 || !sent_done {
    match next(&mut ring) {
      Event::Received { token: 3, buf } => {
        got.extend_from_slice(buf.data());
        ring.recycle(buf);
      }
      Event::Sent {
        token: 4,
        sent: 7,
        failed: None,
        ..
      } => sent_done = true,
      other => panic!("unexpected event: {other:?}"),
    }
  }
  assert_eq!(got, b"ipv6-ok");
  ring.finish(SECOND).unwrap();
}
