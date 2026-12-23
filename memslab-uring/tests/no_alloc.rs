//! After `Ring::new` nothing allocates on the ring's thread, whatever the ring is
//! asked for, and also at its limits and at its end.

#![cfg(target_os = "linux")]

use std::{
  net::{Shutdown, SocketAddr, TcpListener},
  os::fd::OwnedFd,
  time::Duration,
};

use memslab::{ClassSpec, HeapFallback, LocalSlabPool, PoolConfig};
use memslab_seal::{OnAllocation, Sealable, seal};
use memslab_uring::{Event, RecvEnd, Ring, RingConfig, SubmitError, TxBuf, Wait};
use rustix::{
  io::{read, write},
  net::{AddressFamily, SocketFlags, SocketType, accept_with, connect, socket_with, socketpair},
};

#[global_allocator]
static ALLOCATOR: Sealable = Sealable::system();

fn stream() -> (OwnedFd, OwnedFd) {
  let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
  socketpair(AddressFamily::UNIX, SocketType::STREAM, flags, None).unwrap()
}

/// Both ends of a TCP connection.
fn connection(listener: &TcpListener) -> (OwnedFd, OwnedFd) {
  let flags = SocketFlags::CLOEXEC;
  let far = socket_with(AddressFamily::INET, SocketType::STREAM, flags, None).unwrap();
  connect(&far, &listener.local_addr().unwrap()).unwrap();
  (accept_with(listener, flags).unwrap(), far)
}

/// A pool that never turns to the heap.
fn pool(slots: u16) -> LocalSlabPool {
  let config = PoolConfig::new()
    .with_classes(&[ClassSpec::at_least(1, slots)])
    .with_heap_fallback(HeapFallback::Never);
  LocalSlabPool::new(config).unwrap()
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

#[test]
fn a_ring_allocates_nothing_after_its_creation() {
  let pool = pool(8);
  let mut ring = Ring::new(&RingConfig::new(8, 4), &pool).unwrap();

  let seal = seal(OnAllocation::Count).unwrap();
  let waker = ring.waker();
  for round in 0..100 {
    let mut places = [None; 4];
    for place in &mut places {
      *place = Some(ring.adopt(stream().0).unwrap());
    }
    let refused = ring.adopt(stream().0).unwrap_err();
    assert_eq!(refused.error(), SubmitError::Full);
    for place in places.into_iter().flatten() {
      assert!(ring.descriptor(place).is_some());
      ring.close(place, round).unwrap();
    }
    ring.turn(Wait::forever()).unwrap();
    let mut closed = 0;
    while let Some(event) = ring.next_event() {
      assert!(matches!(event, Event::Closed { token } if token == round));
      closed += 1;
    }
    assert_eq!(closed, 4);

    waker.clone().wake();
    ring.turn(Wait::forever()).unwrap();
    assert!(matches!(ring.next_event(), Some(Event::Woken)));
    ring.turn(Wait::now()).unwrap();
    ring.turn(Wait::up_to(Duration::from_micros(10))).unwrap();
    assert!(ring.next_event().is_none());
    assert_eq!(ring.stats().strays, 0);
  }
  ring.finish(Duration::from_secs(1)).unwrap();
  assert_eq!(seal.count(), 0);
}

/// Receives that find buffers, wait for them, end and are cancelled, and buffers
/// that go round, go back to the pool and are kept.
#[test]
fn receiving_allocates_nothing() {
  let pool = pool(3);
  let (class, _) = pool.classes().next().unwrap();
  let config = RingConfig::new(8, 4).with_rx(2);
  let mut ring = Ring::new(&config, &pool).unwrap();
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();

  let seal = seal(OnAllocation::Count).unwrap();
  for round in 0..100 {
    let ends = || {
      if round % 2 == 0 {
        stream()
      } else {
        connection(&listener)
      }
    };
    let (one, other) = (ends(), ends());
    let sockets = [one.0, other.0].map(|near| ring.adopt(near).unwrap());
    let mut fars = [Some(one.1), Some(other.1)];
    let receives = [0, 1].map(|which| ring.recv(sockets[which], class, which as u64).unwrap());
    let refused = ring.recv(sockets[0], class, 9).unwrap_err();
    assert_eq!(refused, SubmitError::RecvInFlight);
    // Five times what one buffer holds, so that all of them are used up.
    for far in fars.iter().flatten() {
      assert_eq!(write(far, &[7; 5 * 4096]), Ok(5 * 4096));
    }
    let (mut kept, mut got, mut count) = (None, [0; 2], 0);
    while got != [5 * 4096; 2] {
      let Event::Received { token, buf } = next(&mut ring) else {
        panic!("not bytes");
      };
      got[token as usize] += buf.data().len();
      count += 1;
      match count % 3 {
        0 => ring.recycle(buf),
        1 => drop(buf),
        // Until the next one is kept.
        _ => drop(kept.replace(buf)),
      }
    }
    assert!(kept.is_some() && count >= 10);
    drop(kept);
    fars[0] = None;
    assert!(matches!(
      next(&mut ring),
      Event::RecvEnded { token: 0, why } if why == RecvEnd::Eof
    ));
    assert!(ring.cancel(receives[1]));
    assert!(matches!(
      next(&mut ring),
      Event::RecvEnded { token: 1, why } if why == RecvEnd::Cancelled
    ));
    for socket in sockets {
      ring.close(socket, round).unwrap();
      assert!(matches!(next(&mut ring), Event::Closed { token } if token == round));
    }
  }
  ring.finish(Duration::from_secs(1)).unwrap();
  assert_eq!(seal.count(), 0);
}

/// Sends of every kind: some that wait for room, some that go on, one that is
/// cancelled, and one that comes back. The vector and the lease are the same all
/// the time.
#[test]
fn sending_allocates_nothing() {
  let pool = pool(4);
  let (class, _) = pool.classes().next().unwrap();
  let config = RingConfig::new(8, 4).with_rx(2);
  let mut ring = Ring::new(&config, &pool).unwrap();
  let mut vec = vec![7; 1_000_000];
  let mut lease = pool.checkout_slot(class).unwrap();
  lease.extend_from_slice(&[7; 3000]).unwrap();
  let mut some = vec![0; 100_000];

  let seal = seal(OnAllocation::Count).unwrap();
  for round in 0..20 {
    let (near, far) = stream();
    let socket = ring.adopt(near).unwrap();
    ring.send(socket, vec, 1).unwrap();
    let refused = ring.send(socket, lease, 2).unwrap_err();
    let TxBuf::Lease(back) = refused.into_inner() else {
      panic!("not the lease");
    };
    let mut got = 0;
    let bytes = loop {
      ring.turn(Wait::now()).unwrap();
      if let Some(Event::Sent { sent, bytes, .. }) = ring.next_event() {
        assert_eq!(sent, 1_000_000);
        break bytes;
      }
      if let Ok(count) = read(&far, &mut some[..]) {
        got += count;
      }
    };
    let Some(TxBuf::Vec(back_again)) = bytes else {
      panic!("not the vector");
    };
    vec = back_again;
    while let Ok(count) = read(&far, &mut some[..]) {
      got += count;
    }
    assert_eq!(got, 1_000_000);

    let send = ring.send(socket, back, 3).unwrap();
    assert!(ring.cancel(send));
    let Event::Sent {
      failed: Some(_),
      bytes: Some(TxBuf::Lease(back)),
      ..
    } = next(&mut ring)
    else {
      panic!("not the lease");
    };
    lease = back;
    ring.recv(socket, class, 4).unwrap();
    assert_eq!(write(&far, b"back"), Ok(4));
    let Event::Received { buf, .. } = next(&mut ring) else {
      panic!("not bytes");
    };
    ring.send(socket, buf, 5).unwrap();
    assert!(matches!(next(&mut ring), Event::Sent { bytes: None, .. }));
    ring.shutdown(socket, Shutdown::Write).unwrap();
    ring.close(socket, round).unwrap();
    assert!(matches!(
      next(&mut ring),
      Event::RecvEnded {
        why: RecvEnd::Cancelled,
        ..
      }
    ));
    assert!(matches!(next(&mut ring), Event::Closed { .. }));
  }
  ring.finish(Duration::from_secs(1)).unwrap();
  assert_eq!(seal.count(), 0);
}

/// One message for eight connections: no copy of it, and no block for its readers.
#[test]
fn one_message_to_many_allocates_nothing() {
  let pool = pool(4);
  let (class, _) = pool.classes().next().unwrap();
  let config = RingConfig::new(8, 8).with_rx(1);
  let mut ring = Ring::new(&config, &pool).unwrap();
  let ends: Vec<_> = (0..8)
    .map(|_| {
      let (near, far) = stream();
      (ring.adopt(near).unwrap(), far)
    })
    .collect();
  let mut got = [0; 4096];

  let seal = seal(OnAllocation::Count).unwrap();
  for round in 0..100 {
    let mut lease = pool.checkout_slot(class).unwrap();
    lease.extend_from_slice(&[round; 3000]).unwrap();
    let message = lease.into_shared().unwrap();
    for (socket, _) in &ends {
      ring.send(*socket, message.clone(), 0).unwrap();
    }
    drop(message);
    for _ in &ends {
      let sent = next(&mut ring);
      assert!(matches!(sent, Event::Sent { sent: 3000, .. }));
    }
    for (_, far) in &ends {
      assert_eq!(read(far, &mut got[..]), Ok(3000));
      assert_eq!(got[..3000], [round; 3000]);
    }
  }
  ring.finish(Duration::from_secs(1)).unwrap();
  assert_eq!(seal.count(), 0);
}

/// Accepts that bring a connection, and one that is cancelled.
#[test]
fn accepting_allocates_nothing() {
  let pool = pool(2);
  let mut ring = Ring::new(&RingConfig::new(8, 4), &pool).unwrap();
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let address: SocketAddr = listener.local_addr().unwrap();
  let listener = ring.adopt(listener.into()).unwrap();

  let seal = seal(OnAllocation::Count).unwrap();
  for round in 0..50 {
    let accept = ring.accept(listener, 1).unwrap();
    let flags = SocketFlags::CLOEXEC;
    let peer = socket_with(AddressFamily::INET, SocketType::STREAM, flags, None).unwrap();
    connect(&peer, &address).unwrap();
    let Event::Accepted { token: 1, result } = next(&mut ring) else {
      panic!("not a connection");
    };
    let (socket, from) = result.unwrap();
    assert!(from.is_some() && !ring.cancel(accept));
    ring.close(socket, round).unwrap();
    assert!(matches!(next(&mut ring), Event::Closed { token } if token == round));
    let accept = ring.accept(listener, 2).unwrap();
    ring.turn(Wait::now()).unwrap();
    assert!(ring.cancel(accept));
    assert!(matches!(
      next(&mut ring),
      Event::Accepted {
        token: 2,
        result: Err(_)
      }
    ));
  }
  ring.finish(Duration::from_secs(1)).unwrap();
  assert_eq!(seal.count(), 0);
}
