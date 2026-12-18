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
use memslab::{HeapBufPool, LocalSlabPool, PoolConfig};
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
}
