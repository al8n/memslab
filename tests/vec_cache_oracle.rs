//! The allocation oracle for [`LocalVecCache`] and [`InFlightVec`]: startup
//! allocation counts, failed construction cleanup, zero-alloc steady state,
//! refusal frees, wipe probes, and V8's two-in-flight recycle gate.
#![cfg(any(feature = "std", feature = "alloc"))]

#[allow(dead_code)]
#[path = "support/counting.rs"]
mod counting;

use std::{collections::VecDeque, mem};

use counting::{Counting, Counts, measure};
use memslab::{InFlightVec, LocalVecCache, Recycled, VecCacheConfig, VecCacheError};

#[global_allocator]
static A: Counting = Counting;

const SECRET: &[u8; 12] = b"SECRETSECRET";

fn arm() {
  // SAFETY: every block the probe catches in these tests had at least 12
  // initialized bytes (`SECRET` or its wipe).
  unsafe { counting::arm_probe(SECRET.len()) };
}

fn probed() -> [u8; 12] {
  let probe = counting::take_probe().expect("armed probe caught a freed block");
  probe[..12].try_into().unwrap()
}

#[test]
fn new_makes_one_plus_count_allocations() {
  let (cache, counts) = measure(|| LocalVecCache::new(VecCacheConfig::new(4, 1024)).unwrap());
  assert_eq!(
    counts,
    Counts {
      allocs: 5,
      deallocs: 0,
      reallocs: 0,
    }
  );
  drop(cache);
}

#[test]
fn a_count_past_the_address_space_is_refused_without_allocating() {
  let (res, counts) = measure(|| LocalVecCache::new(VecCacheConfig::new(usize::MAX, 1)));
  match res {
    Err(VecCacheError::Alloc(failed)) => assert_eq!(failed.bytes(), usize::MAX),
    Err(other) => panic!("expected Alloc, got {other:?}"),
    Ok(_) => panic!("expected failure, got Ok"),
  }
  assert_eq!(counts, Counts::default());
}

#[test]
fn failed_new_frees_what_it_made() {
  let cfg = VecCacheConfig::new(4, 1024);
  let stack_bytes = 4 * mem::size_of::<Option<Vec<u8>>>();
  for n in 0..=4_u32 {
    counting::fail_nth_alloc(n);
    let (res, counts) = measure(|| LocalVecCache::new(cfg));
    match res {
      Err(VecCacheError::Alloc(failed)) => {
        let expected_bytes = if n == 0 { stack_bytes } else { 1024 };
        assert_eq!(failed.bytes(), expected_bytes, "n = {n}");
      }
      Err(other) => panic!("n = {n}: expected Alloc, got {other:?}"),
      Ok(_) => panic!("n = {n}: expected failure, got Ok"),
    }
    assert_eq!(counts.allocs, u64::from(n), "n = {n}");
    assert_eq!(counts.allocs, counts.deallocs, "n = {n}");
    assert_eq!(counts.reallocs, 0, "n = {n}");
  }
}

#[test]
fn take_and_caching_recycle_never_allocate() {
  for zeroize in [false, true] {
    let cache =
      LocalVecCache::new(VecCacheConfig::new(2, 128).with_zeroize_on_return(zeroize)).unwrap();
    let ((), counts) = measure(|| {
      let mut a = cache.take().unwrap();
      let mut b = cache.take().unwrap();
      assert!(cache.take().is_none());
      a.extend_from_slice(SECRET);
      b.extend_from_slice(SECRET);
      let ha = InFlightVec::new(a);
      let hb = InFlightVec::new(b);
      assert_eq!(cache.recycle(ha.complete()), Recycled::Cached);
      assert_eq!(cache.recycle(hb.complete()), Recycled::Cached);
      let _ = cache.config();
      let _ = cache.stats();
    });
    assert_eq!(counts, Counts::default(), "zeroize = {zeroize}");
  }
}

#[test]
fn a_refusal_frees_exactly_its_block() {
  let cache = LocalVecCache::new(VecCacheConfig::new(1, 128)).unwrap();

  let mut small = Vec::new();
  small.try_reserve_exact(64).unwrap();
  let (res, counts) = measure(|| cache.recycle(small));
  assert_eq!(res, Recycled::Undersized);
  assert_eq!(
    counts,
    Counts {
      allocs: 0,
      deallocs: 1,
      reallocs: 0,
    }
  );

  let mut big = Vec::new();
  big.try_reserve_exact(512).unwrap();
  let (res, counts) = measure(|| cache.recycle(big));
  assert_eq!(res, Recycled::Oversized);
  assert_eq!(
    counts,
    Counts {
      allocs: 0,
      deallocs: 1,
      reallocs: 0,
    }
  );

  let mut full = Vec::new();
  full.try_reserve_exact(128).unwrap();
  let (res, counts) = measure(|| cache.recycle(full));
  assert_eq!(res, Recycled::Full);
  assert_eq!(
    counts,
    Counts {
      allocs: 0,
      deallocs: 1,
      reallocs: 0,
    }
  );
}

#[test]
fn wipe_zeroes_a_refused_block() {
  let cache = LocalVecCache::new(VecCacheConfig::new(1, 64).with_zeroize_on_return(true)).unwrap();
  let mut foreign = Vec::with_capacity(128);
  foreign.extend_from_slice(SECRET);
  arm();
  assert_eq!(cache.recycle(foreign), Recycled::Oversized);
  assert_eq!(probed(), [0; 12]);
}

#[test]
fn no_wipe_keeps_a_refused_block() {
  let cache = LocalVecCache::new(VecCacheConfig::new(1, 64)).unwrap();
  let mut foreign = Vec::with_capacity(128);
  foreign.extend_from_slice(SECRET);
  arm();
  assert_eq!(cache.recycle(foreign), Recycled::Oversized);
  assert_eq!(&probed(), SECRET);
}

#[test]
fn wipe_zeroes_a_cached_block_at_drop() {
  let cache = LocalVecCache::new(VecCacheConfig::new(1, 64).with_zeroize_on_return(true)).unwrap();
  let mut v = cache.take().unwrap();
  v.extend_from_slice(SECRET);
  assert_eq!(cache.recycle(v), Recycled::Cached);
  arm();
  drop(cache);
  assert_eq!(probed(), [0; 12]);
}

#[test]
fn wipe_covers_the_bytes_past_len() {
  let cache = LocalVecCache::new(VecCacheConfig::new(1, 64).with_zeroize_on_return(true)).unwrap();
  let mut v = cache.take().unwrap();
  v.extend_from_slice(SECRET);
  // `clear` leaves the bytes in the block's spare capacity.
  v.clear();
  assert_eq!(cache.recycle(v), Recycled::Cached);
  arm();
  drop(cache);
  assert_eq!(probed(), [0; 12]);
}

#[test]
fn no_wipe_keeps_a_cached_block_at_drop() {
  let cache = LocalVecCache::new(VecCacheConfig::new(1, 64)).unwrap();
  let mut v = cache.take().unwrap();
  v.extend_from_slice(SECRET);
  assert_eq!(cache.recycle(v), Recycled::Cached);
  arm();
  drop(cache);
  assert_eq!(&probed(), SECRET);
}

#[test]
fn recycle_gate_two_in_flight() {
  let cache = LocalVecCache::new(VecCacheConfig::new(4, 4096)).unwrap();
  let mut in_flight: VecDeque<InFlightVec> = VecDeque::with_capacity(4);
  let ((), counts) = measure(|| {
    for _ in 0..1000 {
      let mut v = cache.take().expect("cache never empties with 2 in flight");
      v.reserve(2048);
      v.extend(std::iter::repeat_n(0x5A, 2048));
      in_flight.push_back(InFlightVec::new(v));
      while in_flight.len() > 2 {
        let done = in_flight.pop_front().unwrap().complete();
        assert_eq!(cache.recycle(done), Recycled::Cached);
      }
    }
  });
  assert_eq!(counts, Counts::default());
  while let Some(held) = in_flight.pop_front() {
    assert_eq!(cache.recycle(held.complete()), Recycled::Cached);
  }
}
