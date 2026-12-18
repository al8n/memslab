//! The allocations of every subject, counted by the counting allocator of
//! `tests/support/counting.rs`: per B0 pair (an RX take and give), per B1
//! operation, per B2 operation (a 650 KiB snapshot) and per B3 steady cycle;
//! B2's copy flag; and B2's VmRSS before and after 1000 snapshots, on Linux.
//!
//! A plain `main`. It panics if a slab steady-state pair allocates, or if a
//! heap-backed hand-off copied. Every argument, cargo's `--bench` among them,
//! is ignored.

#[allow(dead_code)]
#[path = "../../tests/support/counting.rs"]
mod counting;

use counting::{Counting, Counts, measure};
use memslab::{
  HeapBufPool, InFlightVec, LocalSlabPool, LocalVecCache, PoolConfig, Recycled, ScratchSlab,
  VecCacheConfig,
};
use memslab_bench::{
  BenchPool, Dir, HeapSubject, RX_LEN, RetainedBufs, SlabSubject, small_post, snapshot,
  steady_cycle, vm_rss_kib,
};

#[global_allocator]
static A: Counting = Counting;

/// The operations each count averages over, after one warm-up.
const TIMES: u64 = 100;

/// The B2 body.
const SNAPSHOT: usize = 650 * 1024;

/// The connections a B3 steady cycle makes active.
const ACTIVE: usize = 20;

/// The calls into the allocator per run of `op`, averaged over `TIMES` runs
/// after one warm-up.
fn per<P: BenchPool>(pool: &mut P, mut op: impl FnMut(&mut P)) -> (f64, f64) {
  op(pool);
  let (
    (),
    Counts {
      allocs, deallocs, ..
    },
  ) = measure(|| {
    for _ in 0..TIMES {
      op(pool);
    }
  });
  (allocs as f64 / TIMES as f64, deallocs as f64 / TIMES as f64)
}

fn kib(rss: Option<u64>) -> String {
  rss.map_or_else(|| "n/a".to_owned(), |kib| format!("{kib} KiB"))
}

/// Counts one subject, prints its line, and returns its B0 pair's
/// allocations and B2's copy flag.
fn count<P: BenchPool>(mut pool: P) -> (f64, bool) {
  let b0 = per(&mut pool, |pool| {
    let lease = pool.take(0, Dir::Rx, RX_LEN);
    pool.give(0, Dir::Rx, lease);
  });
  let b1 = per(&mut pool, |pool| small_post(pool, 0));
  let b2 = per(&mut pool, |pool| drop(snapshot(pool, SNAPSHOT)));
  let b3 = per(&mut pool, |pool| steady_cycle(pool, ACTIVE));
  let (_, copied) = snapshot(&mut pool, SNAPSHOT);
  let before = vm_rss_kib();
  for _ in 0..1000 {
    drop(snapshot(&mut pool, SNAPSHOT));
  }
  let after = vm_rss_kib();
  println!(
    "{}: allocs/frees per B0 pair {:.2}/{:.2}, per B1 op {:.2}/{:.2}, per B2 op {:.2}/{:.2}, per B3 cycle {:.2}/{:.2}; B2 copied: {copied}; B2 VmRSS {} before 1000 snapshots, {} after",
    P::NAME,
    b0.0,
    b0.1,
    b1.0,
    b1.1,
    b2.0,
    b2.1,
    b3.0,
    b3.1,
    kib(before),
    kib(after),
  );
  (b0.0, copied)
}

fn main() {
  count(RetainedBufs::new(ACTIVE));
  let (_, heap_copied) = count(HeapSubject(HeapBufPool::new()));
  assert!(!heap_copied, "the heap's hand-off copied");
  let (slab_pair, slab_copied) = count(SlabSubject::new(
    LocalSlabPool::new(PoolConfig::new()).expect("the default pool builds"),
  ));
  assert!(slab_pair == 0.0, "a slab steady-state pair allocated");
  assert!(!slab_copied, "the slab's heap-backed hand-off copied");

  let mut scratch = ScratchSlab::new(32 << 10).expect("32 KiB scratch builds");
  {
    let mut scope = scratch.scope();
    scope.take(1024).expect("1 KiB fits").fill(0x5A);
  }
  let ((), scratch_counts) = measure(|| {
    for _ in 0..TIMES {
      let mut scope = scratch.scope();
      scope.take(1024).expect("1 KiB fits").fill(0x5A);
    }
  });
  let scratch_allocs = scratch_counts.allocs as f64 / TIMES as f64;
  let scratch_frees = scratch_counts.deallocs as f64 / TIMES as f64;
  println!("scratch: allocs/frees per scope+take {scratch_allocs:.2}/{scratch_frees:.2}");
  assert!(
    scratch_counts.allocs == 0 && scratch_counts.deallocs == 0 && scratch_counts.reallocs == 0,
    "scratch steady state allocated"
  );

  let vec_cache = LocalVecCache::new(VecCacheConfig::new(4, 16_384)).expect("vec cache builds");
  {
    let mut v = vec_cache.take().expect("vec available");
    v.extend_from_slice(&[0x5A; 1024]);
    let held = InFlightVec::new(v);
    assert_eq!(vec_cache.recycle(held.complete()), Recycled::Cached);
  }
  let ((), cache_counts) = measure(|| {
    for _ in 0..TIMES {
      let mut v = vec_cache.take().expect("vec available");
      v.extend_from_slice(&[0x5A; 1024]);
      let held = InFlightVec::new(v);
      assert_eq!(vec_cache.recycle(held.complete()), Recycled::Cached);
    }
  });
  let cache_allocs = cache_counts.allocs as f64 / TIMES as f64;
  let cache_frees = cache_counts.deallocs as f64 / TIMES as f64;
  println!("vec_cache: allocs/frees per take+recycle {cache_allocs:.2}/{cache_frees:.2}");
  assert!(
    cache_counts.allocs == 0 && cache_counts.deallocs == 0 && cache_counts.reallocs == 0,
    "vec_cache steady state allocated"
  );

  let ((), vec_counts) = measure(|| {
    for _ in 0..TIMES {
      let mut v = Vec::with_capacity(std::hint::black_box(16_384));
      v.extend_from_slice(std::hint::black_box(&[0x5A; 1024]));
      drop(std::hint::black_box(v));
    }
  });
  let vec_allocs = vec_counts.allocs as f64 / TIMES as f64;
  let vec_frees = vec_counts.deallocs as f64 / TIMES as f64;
  println!("vec_per_call: allocs/frees per op {vec_allocs:.2}/{vec_frees:.2}");
}
