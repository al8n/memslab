//! The public ring, over the kernel of this machine.

#![cfg(not(any(miri, memslab_msan)))]

use std::{
  os::fd::{AsRawFd, OwnedFd},
  thread,
  time::Instant,
};

use memslab::PoolConfig;
use rustix::{
  io::{Errno, read},
  net::{AddressFamily, SocketFlags, SocketType, socketpair},
};

use super::*;

fn ring(ops: u32, sockets: u32) -> Ring {
  let pool = LocalSlabPool::new(PoolConfig::new()).unwrap();
  Ring::new(&RingConfig::new(ops, sockets), &pool).unwrap()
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
  assert!(rings[0].descriptor(sockets[0]).is_some());
  let op = OpId {
    ring: sockets[1].ring,
    key: sockets[1].key,
  };
  assert!(!rings[0].cancel(op) && !rings[1].cancel(op));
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
