use std::{format, vec::Vec};

use super::*;
use crate::{ClassSpec, HeapFallback, LocalSlabPool, PoolConfig, SizeClass};

/// A pool of so many slots of 4096 bytes, which wipes them if `zeroize`.
fn pool(slots: u16, zeroize: bool) -> LocalSlabPool {
  let config = PoolConfig::new()
    .with_classes(&[ClassSpec::new(4096, slots)])
    .with_heap_fallback(HeapFallback::OversizeAndExhausted)
    .with_zeroize_on_return(zeroize);
  LocalSlabPool::new(config).unwrap()
}

/// How many slots are free.
fn free(pool: &LocalSlabPool) -> u16 {
  pool.stats(SizeClass::new(0).unwrap()).unwrap().free()
}

/// A lease whose data is `bytes`, behind two that were consumed.
fn lease_of(pool: &LocalSlabPool, bytes: &[u8]) -> SlabLease {
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(b"__").unwrap();
  lease.extend_from_slice(bytes).unwrap();
  lease.consume(2).unwrap();
  lease
}

#[test]
fn every_reader_has_the_same_bytes() {
  let pool = pool(1, false);
  let lease = lease_of(&pool, b"news");
  let place = lease.data().as_ptr();
  let first = lease.into_shared().unwrap();
  let more: Vec<SharedLease> = (0..3).map(|_| first.clone()).collect();
  let readers: Vec<&[u8]> = more.iter().chain([&first]).map(SharedLease::data).collect();
  for data in readers {
    assert_eq!((data, data.as_ptr()), (&b"news"[..], place));
  }
}

/// Whichever reader goes last, and not before.
#[test]
fn the_slot_goes_back_with_the_last_reader() {
  for order in [
    [0, 1, 2],
    [0, 2, 1],
    [1, 0, 2],
    [1, 2, 0],
    [2, 0, 1],
    [2, 1, 0],
  ] {
    let pool = pool(2, false);
    let lease = lease_of(&pool, b"news");
    let slot = lease.slot();
    let first = lease.into_shared().unwrap();
    let second = first.clone();
    // The third is a copy of a copy.
    let mut readers = [Some(second.clone()), Some(first), Some(second)];
    for (gone, next) in order.into_iter().enumerate() {
      assert_eq!(free(&pool), 1, "{gone} of {order:?} are gone");
      for reader in readers.iter().flatten() {
        assert_eq!(reader.data(), b"news");
      }
      readers[next] = None;
    }
    assert_eq!(free(&pool), 2);
    // It serves as before, and can be shared again.
    let lease = lease_of(&pool, b"more");
    assert_eq!(lease.slot(), slot);
    let again = lease.into_shared().unwrap();
    assert_eq!(again.data(), b"more");
    drop(again);
    assert_eq!(free(&pool), 2);
  }
}

#[test]
fn a_heap_lease_comes_back_as_it_was() {
  let pool = pool(1, false);
  let held = pool.checkout(0).unwrap();
  let lease = lease_of(&pool, b"news");
  assert!(lease.is_heap());
  let (place, spare) = (lease.as_ptr(), lease.spare_len());
  let lease = lease.into_shared().unwrap_err();
  assert_eq!(lease.data(), b"news");
  assert_eq!((lease.as_ptr(), lease.spare_len()), (place, spare));
  drop(held);
}

#[test]
fn an_empty_lease_can_be_shared() {
  let pool = pool(1, true);
  let empty = pool.checkout(0).unwrap().into_shared().unwrap();
  assert!(empty.data().is_empty() && empty.clone().data().is_empty());
  drop(empty);
  assert_eq!(free(&pool), 1);
}

/// Nothing is wiped while somebody reads, and then all that the lease has
/// committed.
#[test]
fn the_last_reader_wipes() {
  for zeroize in [true, false] {
    let pool = pool(1, zeroize);
    let first = lease_of(&pool, b"SECRET").into_shared().unwrap();
    let last = first.clone();
    drop(first);
    assert_eq!(last.data(), b"SECRET");
    drop(last);
    let mut next = pool.checkout(0).unwrap();
    assert!(!next.is_heap());
    // SAFETY: the lease that was shared had committed these eight bytes, and the
    // wipe, when on, wrote zeroes over them, so they are initialized.
    let seen = unsafe { next.spare_mut()[..8].assume_init_ref() };
    let want: &[u8] = if zeroize { &[0; 8] } else { b"__SECRET" };
    assert_eq!(seen, want, "zeroize: {zeroize}");
  }
}

/// A slot that is read is not free, whatever a trim gives back around it.
#[test]
fn a_trim_leaves_the_readers_alone() {
  let pool = pool(16, false);
  let mut leases: Vec<SlabLease> = (0..16).map(|_| lease_of(&pool, &[7; 4094])).collect();
  let reader = leases.remove(5).into_shared().unwrap();
  let other = reader.clone();
  drop(leases);
  pool.trim(0);
  assert_eq!(reader.data(), [7; 4094]);
  drop(reader);
  pool.trim(0);
  assert_eq!(other.data(), [7; 4094]);
}

#[test]
fn readers_outlive_their_pool() {
  let pool = pool(1, false);
  let first = lease_of(&pool, b"after").into_shared().unwrap();
  let last = first.clone();
  drop(pool);
  drop(first);
  assert_eq!(last.data(), b"after");
}

#[test]
fn debug_prints_no_byte() {
  let pool = pool(1, false);
  let shared = lease_of(&pool, b"secret").into_shared().unwrap();
  assert_eq!(
    format!("{shared:?}"),
    "SharedLease { slot: Some((SizeClass(0), SlotId(0))), head: 2, end: 8, hwm: 8, zeroize: \
     false }"
  );
}
