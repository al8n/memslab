//! After `Ring::new` nothing allocates on the ring's thread, whatever the ring is
//! asked for, and also at its limits and at its end.

#![cfg(target_os = "linux")]

use std::{
  alloc::{GlobalAlloc, Layout, System},
  cell::Cell,
  os::fd::OwnedFd,
  time::Duration,
};

use memslab::{LocalSlabPool, PoolConfig};
use memslab_uring::{Event, Ring, RingConfig, SubmitError, Wait};
use rustix::net::{AddressFamily, SocketFlags, SocketType, socketpair};

/// The system's allocator, which counts what the calling thread asks it for.
struct Counting;

thread_local! {
  static COUNT: Cell<u64> = const { Cell::new(0) };
}

fn count() {
  // Not at the end of the thread, when the counter may be gone.
  let _ = COUNT.try_with(|count| count.set(count.get() + 1));
}

// SAFETY: every method hands its arguments to the system's allocator, and gives
// back what that returns.
unsafe impl GlobalAlloc for Counting {
  unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
    count();
    // SAFETY: the caller's.
    unsafe { System.alloc(layout) }
  }

  unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
    count();
    // SAFETY: the caller's.
    unsafe { System.alloc_zeroed(layout) }
  }

  unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
    count();
    // SAFETY: the caller's.
    unsafe { System.realloc(at, layout, size) }
  }

  unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
    // SAFETY: the caller's.
    unsafe { System.dealloc(at, layout) }
  }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn socket() -> OwnedFd {
  let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
  let (near, _far) = socketpair(AddressFamily::UNIX, SocketType::STREAM, flags, None).unwrap();
  near
}

#[test]
fn a_ring_allocates_nothing_after_its_creation() {
  let before = COUNT.get();
  let pool = LocalSlabPool::new(PoolConfig::new()).unwrap();
  let mut ring = Ring::new(&RingConfig::new(8, 4), &pool).unwrap();
  assert!(COUNT.get() > before, "the counter counts");

  let before = COUNT.get();
  let waker = ring.waker();
  for round in 0..100 {
    let mut places = [None; 4];
    for place in &mut places {
      *place = Some(ring.adopt(socket()).unwrap());
    }
    let refused = ring.adopt(socket()).unwrap_err();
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
  assert_eq!(COUNT.get(), before);
}
