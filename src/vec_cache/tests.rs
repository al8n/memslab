use std::{format, vec::Vec};

use super::{InFlightVec, LocalVecCache, Recycled, VecCacheConfig};
use crate::VecCacheError;

const SECRET: &[u8; 12] = b"SECRETSECRET";

#[test]
fn config_builders_and_accessors() {
  let cfg = VecCacheConfig::new(4, 1024);
  assert_eq!(cfg.count(), 4);
  assert_eq!(cfg.capacity(), 1024);
  assert_eq!(cfg.max_capacity(), 1024);
  assert!(!cfg.zeroize_on_return());

  let cfg = cfg.with_max_capacity(2048).with_zeroize_on_return(true);
  assert_eq!(cfg.count(), 4);
  assert_eq!(cfg.capacity(), 1024);
  assert_eq!(cfg.max_capacity(), 2048);
  assert!(cfg.zeroize_on_return());
}

#[test]
fn new_refuses_bad_configs_as_config() {
  let zero_count = VecCacheConfig::new(0, 64);
  assert_eq!(
    LocalVecCache::new(zero_count).unwrap_err(),
    VecCacheError::Config(zero_count)
  );

  let zero_cap = VecCacheConfig::new(2, 0);
  assert_eq!(
    LocalVecCache::new(zero_cap).unwrap_err(),
    VecCacheError::Config(zero_cap)
  );

  let bad_cap = VecCacheConfig::new(2, 128).with_max_capacity(64);
  assert_eq!(
    LocalVecCache::new(bad_cap).unwrap_err(),
    VecCacheError::Config(bad_cap)
  );
}

#[test]
fn take_is_lifo_by_block_address() {
  let cache = LocalVecCache::new(VecCacheConfig::new(3, 128)).unwrap();
  let a = cache.take().unwrap();
  let b = cache.take().unwrap();
  let c = cache.take().unwrap();
  let addr_a = a.as_ptr().addr();
  let addr_b = b.as_ptr().addr();
  let addr_c = c.as_ptr().addr();

  assert_eq!(cache.recycle(a), Recycled::Cached);
  assert_eq!(cache.recycle(c), Recycled::Cached);
  assert_eq!(cache.recycle(b), Recycled::Cached);

  let out_b = cache.take().unwrap();
  assert_eq!(out_b.as_ptr().addr(), addr_b);
  let out_c = cache.take().unwrap();
  assert_eq!(out_c.as_ptr().addr(), addr_c);
  let out_a = cache.take().unwrap();
  assert_eq!(out_a.as_ptr().addr(), addr_a);
  drop((out_b, out_c, out_a));
}

#[test]
fn taken_vecs_are_empty_and_in_range() {
  let cfg = VecCacheConfig::new(4, 128);
  let cache = LocalVecCache::new(cfg).unwrap();
  let mut held = Vec::new();
  while let Some(v) = cache.take() {
    assert!(v.is_empty());
    assert!(v.capacity() >= cfg.capacity());
    assert!(v.capacity() <= cache.accept_max());
    held.push(v);
  }
  assert_eq!(held.len(), 4);
  // S2: every `Vec` taken from a fresh cache recycles as `Cached`.
  for v in held {
    assert_eq!(cache.recycle(v), Recycled::Cached);
  }
}

#[test]
fn recycle_follows_the_table_in_order() {
  let cache = LocalVecCache::new(VecCacheConfig::new(1, 128).with_max_capacity(256)).unwrap();
  assert!(cache.accept_max() >= 256);
  // Stack is full right after construction.
  // 1. Undersized wins even when full.
  let small = Vec::with_capacity(64);
  assert_eq!(cache.recycle(small), Recycled::Undersized);
  // 2. Oversized wins even when full.
  let big = Vec::with_capacity(cache.accept_max() + 1);
  assert_eq!(cache.recycle(big), Recycled::Oversized);
  // 3. In-range when full -> Full.
  let in_range = Vec::with_capacity(192);
  assert_eq!(cache.recycle(in_range), Recycled::Full);

  let stats = cache.stats();
  assert_eq!(stats.cached(), 1);
  assert_eq!(stats.undersized(), 1);
  assert_eq!(stats.oversized(), 1);
  assert_eq!(stats.full(), 1);
}

#[test]
fn empty_cache_is_backpressure() {
  let cache = LocalVecCache::new(VecCacheConfig::new(2, 64)).unwrap();
  let a = cache.take().unwrap();
  let b = cache.take().unwrap();
  assert!(cache.take().is_none());
  assert!(cache.take().is_none());
  assert_eq!(cache.stats().cached(), 0);
  assert_eq!(cache.stats().misses(), 2);
  assert_eq!(cache.recycle(a), Recycled::Cached);
  assert_eq!(cache.recycle(b), Recycled::Cached);
}

#[test]
fn recycle_clears_the_vec() {
  let cache = LocalVecCache::new(VecCacheConfig::new(1, 64)).unwrap();
  let mut v = cache.take().unwrap();
  v.extend_from_slice(SECRET);
  assert_eq!(v.len(), SECRET.len());
  assert_eq!(cache.recycle(v), Recycled::Cached);
  let v2 = cache.take().unwrap();
  assert!(v2.is_empty());
  assert_eq!(v2.len(), 0);
}

#[test]
fn stats_count_each_refusal() {
  let cache = LocalVecCache::new(VecCacheConfig::new(1, 64).with_max_capacity(128)).unwrap();
  let held = cache.take().unwrap();
  assert!(cache.take().is_none());

  assert_eq!(cache.recycle(Vec::with_capacity(32)), Recycled::Undersized);
  assert_eq!(cache.recycle(Vec::with_capacity(16)), Recycled::Undersized);
  assert_eq!(
    cache.recycle(Vec::with_capacity(cache.accept_max() + 1)),
    Recycled::Oversized
  );
  assert_eq!(cache.recycle(held), Recycled::Cached);
  assert_eq!(cache.recycle(Vec::with_capacity(64)), Recycled::Full);
  assert_eq!(cache.recycle(Vec::with_capacity(96)), Recycled::Full);
  assert_eq!(cache.recycle(Vec::with_capacity(128)), Recycled::Full);

  let stats = cache.stats();
  assert_eq!(stats.cached(), 1);
  assert_eq!(stats.misses(), 1);
  assert_eq!(stats.undersized(), 2);
  assert_eq!(stats.oversized(), 1);
  assert_eq!(stats.full(), 3);
}

#[test]
fn in_flight_complete_returns_the_same_vec() {
  let cache = LocalVecCache::new(VecCacheConfig::new(1, 64)).unwrap();
  let mut v = cache.take().unwrap();
  v.extend_from_slice(SECRET);
  let ptr = v.as_ptr();
  let len = v.len();
  let cap = v.capacity();

  let held = InFlightVec::new(v);
  assert_eq!(held.as_ptr(), ptr);
  assert_eq!(held.len(), len);
  assert!(!held.is_empty());

  let recovered = held.complete();
  assert_eq!(recovered.as_ptr(), ptr);
  assert_eq!(recovered.len(), len);
  assert_eq!(recovered.capacity(), cap);
  assert_eq!(&recovered[..], SECRET);
  assert_eq!(cache.recycle(recovered), Recycled::Cached);

  let empty_held = InFlightVec::new(Vec::new());
  assert!(empty_held.is_empty());
  assert_eq!(empty_held.len(), 0);
  drop(empty_held.complete());
}

#[test]
fn auto_traits() {
  trait AmbiguousIfSync<A> {
    fn some_item() {}
  }
  impl<T: ?Sized> AmbiguousIfSync<()> for T {}
  impl<T: ?Sized + Sync> AmbiguousIfSync<u8> for T {}

  fn assert_send<T: Send + 'static + Unpin>() {}
  fn assert_send_sync<T: Send + Sync + 'static + Unpin>() {}

  assert_send::<LocalVecCache>();
  <LocalVecCache as AmbiguousIfSync<_>>::some_item();
  assert_send_sync::<InFlightVec>();
  assert_send_sync::<VecCacheConfig>();
}

#[test]
fn debug_prints_no_byte() {
  let cache = LocalVecCache::new(VecCacheConfig::new(1, 64)).unwrap();
  let mut v = cache.take().unwrap();
  v.extend_from_slice(SECRET);
  let held = InFlightVec::new(v);
  let held_dbg = format!("{held:?}");
  let v = held.complete();
  let _ = cache.recycle(v);
  let cache_dbg = format!("{cache:?}");

  for text in [&held_dbg, &cache_dbg] {
    assert!(!text.contains("SECRET"), "leaked SECRET in {text}");
    assert!(!text.contains("83"), "leaked byte 83 ('S') in {text}");
  }
}
