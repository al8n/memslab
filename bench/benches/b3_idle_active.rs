//! B3, a mostly idle connection set: 520 connections, 20 of them active, for
//! each subject. It prints one line per subject: VmRSS after the warm-up, in
//! the steady state and after the burst, and the steady-state cycle latency.
//!
//! A plain `main`, not criterion: `--quick` runs 10 cycles in each phase, and
//! `--full`, like no flag, runs 1000. Every other argument, cargo's `--bench`
//! among them, is ignored. A header line names the allocator and the
//! transparent huge page mode; the slab's line also gives the fewest free
//! slots of each class at any cycle's peak.

use memslab::{HeapBufPool, LocalSlabPool, PoolConfig};
use memslab_bench::{BenchPool, HeapSubject, Report, RetainedBufs, SlabSubject, idle_active};

/// The connections, and how many of them are active in the steady state.
const CONNS: usize = 520;
const ACTIVE: usize = 20;

fn kib(rss: Option<u64>) -> String {
  rss.map_or_else(|| "n/a".to_owned(), |kib| format!("{kib} KiB"))
}

fn run<P: BenchPool>(mut pool: P, cycles: usize) {
  let Report {
    rss_after_warmup,
    rss_steady,
    rss_after_burst,
    p50,
    p99,
    p999,
    min_free,
  } = idle_active(&mut pool, CONNS, ACTIVE, cycles);
  println!(
    "{}: VmRSS {} after the warm-up, {} steady, {} after the burst; cycle p50 {p50} ns, p99 {p99} ns, p99.9 {p999} ns",
    P::NAME,
    kib(rss_after_warmup),
    kib(rss_steady),
    kib(rss_after_burst),
  );
  if !min_free.is_empty() {
    println!(
      "{}: fewest free slots per class at a peak {min_free:?}",
      P::NAME
    );
  }
}

/// The transparent huge page mode, or `n/a` off Linux.
fn thp() -> String {
  std::fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled")
    .map_or_else(|_| "n/a".to_owned(), |mode| mode.trim().to_owned())
}

fn main() {
  let quick = std::env::args().any(|arg| arg == "--quick");
  let cycles = if quick { 10 } else { 1000 };
  println!("allocator: system; transparent huge pages: {}", thp());
  run(RetainedBufs::new(CONNS), cycles);
  run(HeapSubject(HeapBufPool::new()), cycles);
  run(
    SlabSubject::new(LocalSlabPool::new(PoolConfig::new()).unwrap()),
    cycles,
  );
}
