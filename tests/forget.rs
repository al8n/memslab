//! The forget binary (design §6.2, §3.6). Every test here leaks by design and
//! is named `leak_*`. `test = false` keeps this binary out of every `--tests`
//! run, and each tool runs it in a step of its own, with its leak checks off.
#![cfg(any(feature = "std", feature = "alloc"))]

use std::{mem, ptr, slice};

use memslab::{InFlightVec, LocalSlabPool, LocalVecCache, PoolConfig, VecCacheConfig};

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

/// A dropped [`InFlightVec`] leaks its block rather than freeing it, so a
/// read through the saved pointer stays valid (read-only per `Vec::as_ptr`).
#[test]
fn leak_dropped_in_flight_vec_keeps_its_block() {
  let cache = LocalVecCache::new(VecCacheConfig::new(1, 64)).expect("cache builds");
  let mut v = cache.take().expect("slot available");
  let bytes: Vec<u8> = (0_u8..32).collect();
  v.extend_from_slice(&bytes);
  let held = InFlightVec::new(v);
  let ptr = held.as_ptr();
  let len = held.len();
  drop(held);
  // SAFETY: dropping `InFlightVec` leaks the `Vec`'s block, and `[ptr, ptr +
  // len)` is initialized to `bytes`; read-only per `Vec::as_ptr`.
  let read = unsafe { slice::from_raw_parts(ptr, len) };
  assert_eq!(read, &bytes[..]);
}
