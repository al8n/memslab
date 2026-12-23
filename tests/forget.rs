//! The forget binary (design §6.2, §3.6). Every test here leaks by design and
//! is named `leak_*`. `test = false` keeps this binary out of every `--tests`
//! run, and each tool runs it in a step of its own, with its leak checks off.
#![cfg(any(feature = "std", feature = "alloc"))]

use std::{mem, ptr, slice};

use memslab::{LocalSlabPool, PoolConfig};

/// A forgotten lease's `Rc` keeps `PoolInner` and its arenas allocated
/// (§3.6), so its slot stays readable and writable after every pool handle
/// is gone. A use-after-free here is the defect v2 must never meet.
#[test]
fn leak_forgotten_lease_keeps_its_arena() {
  let pool = LocalSlabPool::new(PoolConfig::new()).expect("the default pool builds");
  let clone = pool.clone();
  let mut lease = pool.checkout(64).expect("class 0 has a free slot");
  let bytes: Vec<u8> = (0..64).collect();
  lease
    .extend_from_slice(&bytes)
    .expect("64 bytes fit the slot");
  let start = lease.as_mut_ptr();
  mem::forget(lease);
  drop(pool);
  drop(clone);
  // SAFETY: the forgotten lease's `Rc` keeps its arena allocated, and
  // `[start, start + 64)` is its slot's committed prefix, which nothing else
  // refers to.
  let read = unsafe { slice::from_raw_parts(start, 64) };
  assert_eq!(read, &bytes[..]);
  // SAFETY: as above: the slot is allocated, and nothing else refers to it.
  unsafe { ptr::write_bytes(start, 0x77, 64) };
  // SAFETY: as above, and the line above initialized those bytes.
  let read = unsafe { slice::from_raw_parts(start, 64) };
  assert!(read.iter().all(|&byte| byte == 0x77));
}

/// A forgotten share counts for good. So its slot never goes back, whoever else
/// has let go of it, and stays readable after every pool handle is gone.
#[test]
fn leak_forgotten_share_keeps_its_slot() {
  let pool = LocalSlabPool::new(PoolConfig::new()).expect("the default pool builds");
  let class = pool.class_for(64).expect("a class of such slots");
  let mut lease = pool.checkout_slot(class).expect("a free slot");
  lease
    .extend_from_slice(&[0x77; 64])
    .expect("64 bytes fit the slot");
  let shared = lease.into_shared().expect("a lease of a slot");
  let free = pool.stats(class).expect("the class").free();
  let start = shared.data().as_ptr();
  mem::forget(shared.clone());
  drop(shared);
  assert_eq!(pool.stats(class).expect("the class").free(), free);
  drop(pool);
  // SAFETY: the forgotten share's `Rc` keeps its arena allocated, and
  // `[start, start + 64)` are the bytes that were shared, which nobody writes to.
  let read = unsafe { slice::from_raw_parts(start, 64) };
  assert!(read.iter().all(|&byte| byte == 0x77));
}
