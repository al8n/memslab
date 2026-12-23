//! The ring of buffers, with the simulated kernel's reader on the other side.

use core::sync::atomic::{AtomicU32, Ordering};
use std::thread;

use super::*;
use crate::kernel::sim::buffers::{Buffers, Lent};

const PAGE: usize = 4096;

/// The kernel's side of `ring`.
fn reader(ring: &BufferRing) -> Buffers {
  let registration = ring.registration(0);
  let at = NonNull::new(registration.ring_addr.ptr.cast()).unwrap();
  // SAFETY: the ring outlives the reader in every test.
  unsafe { Buffers::new(at, registration.ring_entries) }
}

/// Lends the buffer `number` at a made-up address, which nobody follows.
fn lend(ring: &mut BufferRing, number: u16) -> Lent {
  let at = core::ptr::without_provenance_mut(0x1000 * (usize::from(number) + 1));
  let len = 100 + u32::from(number);
  // SAFETY: no kernel writes there.
  unsafe { ring.lend(at, len, number) };
  Lent { at, len, number }
}

/// The first place shares its bytes with the tail, and is written again on every
/// lap.
#[test]
fn entries_come_out_whole_over_many_laps() {
  for len in [1, 2, 8] {
    let mut ring = BufferRing::new(len, PAGE).unwrap();
    let mut kernel = reader(&ring);
    assert_eq!(kernel.next(), None);
    // Once around the 16 bits of the tail.
    let laps = if cfg!(miri) { 40 } else { 70_000 };
    for round in 0..laps {
      let count = round % len + 1;
      let lent: Vec<Lent> = (0..count)
        .map(|number| lend(&mut ring, number as u16))
        .collect();
      assert_eq!(kernel.all(), lent);
      for buffer in lent {
        assert_eq!(kernel.next(), Some(buffer));
        kernel.used();
      }
      assert_eq!(kernel.count(), 0);
    }
  }
}

#[test]
fn the_memory_is_whole_pages() {
  for page in [4 << 10, 16 << 10, 64 << 10] {
    for len in [1, 256, 1024, 32_768] {
      let ring = BufferRing::new(len, page).unwrap();
      let registration = ring.registration(3);
      let at = registration.ring_addr.ptr.cast::<u8>();
      assert!(at.addr().is_multiple_of(page));
      assert_eq!((registration.ring_entries, registration.bgid), (len, 3));
      let bytes = (16 * len as usize).next_multiple_of(page);
      assert_eq!(ring.layout.size(), bytes);
      // SAFETY: the byte lies in the last page.
      let last = unsafe { at.add(bytes - 1) };
      // SAFETY: as above, and the memory was zeroed.
      assert_eq!(unsafe { last.read() }, 0);
    }
  }
}

#[test]
fn a_ring_without_an_entry_is_refused() {
  assert!(BufferRing::new(0, PAGE).is_err());
}

/// A pointer that the kernel's thread may use.
struct Sent<T>(T);

// SAFETY: the test says who touches what, and when.
unsafe impl<T> Send for Sent<T> {}

/// The other thread takes the buffers as they come, and writes to each. Nothing
/// but the tail tells it that an entry is there, and nothing but its own count
/// tells this side that a buffer is back. A race detector has to watch it.
#[test]
fn a_kernel_on_another_thread_sees_whole_entries() {
  const LEN: u32 = 4;
  let rounds = if cfg!(miri) { 60_u32 } else { 20_000 };
  let mut ring = BufferRing::new(LEN, PAGE).unwrap();
  let mut memory = [0_u32; LEN as usize];
  let places = memory.as_mut_ptr();
  let used = AtomicU32::new(0);
  let kernel = Sent(reader(&ring));
  thread::scope(|scope| {
    let used = &used;
    scope.spawn(move || {
      let Sent(mut kernel) = { kernel };
      for round in 0..rounds {
        while kernel.count() == 0 {
          thread::yield_now();
        }
        let Lent { at, len, number } = kernel.next().unwrap();
        assert_eq!((len, u32::from(number)), (4, round % LEN));
        // SAFETY: the other side has lent this place, and does not touch it until
        // `used` says that it is back.
        unsafe { at.cast::<u32>().write(round) };
        kernel.used();
        used.store(round + 1, Ordering::Release);
      }
    });
    let mut lent = 0;
    for round in 0..rounds {
      while lent < rounds && lent < round + LEN {
        // SAFETY: the number is below the length of the memory.
        let at = unsafe { places.add((lent % LEN) as usize) };
        // SAFETY: the memory outlives both threads. This place came back, and is
        // not touched before it does again.
        unsafe { ring.lend(at.cast(), 4, (lent % LEN) as u16) };
        lent += 1;
      }
      while used.load(Ordering::Acquire) <= round {
        thread::yield_now();
      }
      // SAFETY: the number is below the length of the memory.
      let at = unsafe { places.add((round % LEN) as usize) };
      // SAFETY: the other side is done with this place.
      assert_eq!(unsafe { at.read() }, round);
    }
  });
}
