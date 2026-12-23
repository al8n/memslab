use core::ptr::NonNull;

use memslab::{ClassSpec, PoolConfig};

use super::*;
use crate::kernel::sim::buffers::{Buffers, Lent};

/// A pool with a class of `slots` slots, and another of 2.
fn pool(slots: u16) -> LocalSlabPool {
  let classes = [ClassSpec::at_least(1, slots), ClassSpec::at_least(8192, 2)];
  LocalSlabPool::new(PoolConfig::new().with_classes(&classes)).unwrap()
}

fn free(pool: &LocalSlabPool, class: usize) -> u16 {
  let (class, _) = pool.classes().nth(class).unwrap();
  pool.stats(class).unwrap().free()
}

/// The kernel's side of each group.
fn readers(groups: &Groups) -> Vec<Buffers> {
  let reader = |registration: io_uring_buf_reg| {
    let at = NonNull::new(registration.ring_addr.ptr.cast()).unwrap();
    // SAFETY: the groups outlive the readers in every test.
    unsafe { Buffers::new(at, registration.ring_entries) }
  };
  groups.registrations().map(reader).collect()
}

/// Fills the next buffer with `bytes`, as the kernel does. Returns its number.
fn fill(kernel: &mut Buffers, bytes: &[u8]) -> u16 {
  let Lent { at, len, number } = kernel.next().unwrap();
  assert!(bytes.len() <= len as usize);
  for (offset, byte) in bytes.iter().enumerate() {
    // SAFETY: the offset lies inside the buffer.
    let at = unsafe { at.add(offset) };
    // SAFETY: the buffer is lent, so nobody else touches it.
    unsafe { at.write(*byte) };
  }
  kernel.used();
  number
}

#[test]
fn a_buffer_goes_to_the_kernel_and_back() {
  let pool = pool(8);
  let mut groups = Groups::new(&pool, 4, 4096).unwrap();
  assert_eq!((groups.len(), groups.counts()), (2, (0, 0)));
  for group in 0..2 {
    groups.fill(group, &pool);
  }
  // The first class has more slots than numbers, the second fewer.
  assert_eq!((groups.lent(0), groups.lent(1)), (4, 2));
  assert_eq!((free(&pool, 0), free(&pool, 1)), (4, 0));
  let mut kernel = readers(&groups);
  assert_eq!((kernel[0].count(), kernel[1].count()), (4, 2));
  let capacities = [0, 1].map(|group: usize| kernel[group].next().unwrap().len);
  assert_eq!(capacities, [4096, 8192]);

  let number = fill(&mut kernel[0], b"some bytes");
  // SAFETY: the kernel has just written these ten bytes.
  let lease = unsafe { groups.take(0, number, 10) }.unwrap();
  assert_eq!(lease.data(), b"some bytes");
  assert_eq!(groups.counts(), (5, 0));
  // Its number is free, and gets another slot.
  groups.fill(0, &pool);
  assert_eq!((groups.lent(0), free(&pool, 0)), (4, 3));
  // The kernel has enough, so this one goes back to the pool.
  groups.lend_again(lease);
  assert_eq!((groups.lent(0), free(&pool, 0)), (4, 4));

  let number = fill(&mut kernel[0], b"more");
  // SAFETY: as above, with four bytes.
  let lease = unsafe { groups.take(0, number, 4) }.unwrap();
  let slot = lease.slot();
  // This one is lent again, and the pool has no part in it.
  groups.lend_again(lease);
  assert_eq!((groups.lent(0), free(&pool, 0)), (4, 4));
  let mut last = None;
  while kernel[0].count() > 0 {
    let number = fill(&mut kernel[0], b"x");
    // SAFETY: as above, with one byte.
    last = unsafe { groups.take(0, number, 1) };
    // What it held before is gone.
    assert_eq!(last.as_ref().unwrap().data(), b"x");
  }
  assert_eq!(last.unwrap().slot(), slot);
}

/// Whatever a completion says, only a buffer that is lent comes back, and only
/// with bytes that it can hold.
#[test]
fn a_buffer_that_cannot_be_is_refused() {
  let pool = pool(2);
  let mut groups = Groups::new(&pool, 4, 4096).unwrap();
  groups.fill(0, &pool);
  let mut kernel = readers(&groups);
  // SAFETY: nothing comes back, so nobody reads what was not written.
  let refused = [(0, 3), (0, 4), (0, u16::MAX), (1, 0), (2, 0), (u8::MAX, 0)]
    .map(|(group, number)| unsafe { groups.take(group, number, 0) }.is_none());
  assert_eq!(refused, [true; 6]);
  assert_eq!((groups.lent(0), free(&pool, 0)), (2, 0));

  let number = fill(&mut kernel[0], b"");
  // SAFETY: the kernel has not written so much, but the slot is too short, so
  // nobody reads it.
  assert!(unsafe { groups.take(0, number, 4097) }.is_none());
  // The buffer stays where it is.
  assert_eq!((groups.lent(0), free(&pool, 0)), (2, 0));
  // SAFETY: the kernel is done with it, and has written nothing.
  assert!(unsafe { groups.take(0, number, 0) }.is_some());
  // SAFETY: nothing comes back.
  assert!(unsafe { groups.take(0, number, 0) }.is_none());
}

/// After an error, the kernel has the buffer or has it not.
#[test]
fn a_doubtful_buffer_stays_until_the_kernel_hands_it_over() {
  let pool = pool(4);
  let mut groups = Groups::new(&pool, 2, 4096).unwrap();
  groups.fill(0, &pool);
  let mut kernel = readers(&groups);
  let number = kernel[0].next().unwrap().number;
  groups.doubt(0, number);
  // A second error changes nothing, and neither does one about nothing.
  groups.doubt(0, number);
  groups.doubt(0, 77);
  groups.doubt(9, 0);
  assert_eq!(groups.counts(), (1, 1));
  // Its number is not free.
  groups.fill(0, &pool);
  assert_eq!((groups.counts(), free(&pool, 0)), ((1, 1), 2));

  // This kernel still had it.
  assert_eq!(fill(&mut kernel[0], b"late"), number);
  // SAFETY: the kernel has just written these four bytes.
  let lease = unsafe { groups.take(0, number, 4) }.unwrap();
  assert_eq!(lease.data(), b"late");
  assert_eq!(groups.counts(), (1, 0));
  groups.lend_again(lease);
  assert_eq!(groups.counts(), (2, 0));
}
