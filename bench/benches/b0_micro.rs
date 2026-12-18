//! B0, the micro operations of the heap and slab subjects, beside the
//! retained buffer's take and give and a bare `Rc` pair:
//!
//! - `checkout_return/{heap,slab}/{len}`: a checkout and its return; the
//!   slab's goes through `checkout_class`, with the class computed once;
//! - `checkout_scan/slab/{len}`: the same through `checkout(len)`, which
//!   scans the classes;
//! - `checkout_fallback/slab/oversize_300k`: a heap lease above every class;
//! - `window/{heap,slab}/*`: the window operations;
//! - `churn/{heap,slab}/64_outstanding`: 64 leases out, one returned in a
//!   seeded random order and replaced;
//! - `checkout_return/retained/16384`: the status quo's RX take and give,
//!   zero-fill included;
//! - `rc/clone_drop`: an `Rc` clone and its drop, the floor the slab pool's
//!   lease pays on top of its pop and push.

use std::{hint::black_box, rc::Rc};

use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use memslab::{HeapBufPool, HeapLease, LocalSlabPool, PoolConfig, SlabLease};
use memslab_bench::{BenchPool, Dir, RX_LEN, RetainedBufs};

/// A kibibyte to write.
const KIB: [u8; 1024] = [0x5A; 1024];

fn checkout_return(c: &mut Criterion) {
  let pool = HeapBufPool::new();
  let mut group = c.benchmark_group("checkout_return/heap");
  for len in [4096_usize, 16_384, 65_536, 262_144] {
    group.bench_with_input(BenchmarkId::from_parameter(len), &len, |b, &len| {
      b.iter(|| drop(black_box(pool.checkout(black_box(len)).unwrap())));
    });
  }
  group.finish();
}

fn window(c: &mut Criterion) {
  let pool = HeapBufPool::new();
  let mut group = c.benchmark_group("window/heap");

  group.bench_function("commit_1k", |b| {
    let mut lease = pool.checkout(16 * 1024).unwrap();
    b.iter(|| {
      lease.spare_mut()[..KIB.len()].write_copy_of_slice(&KIB);
      // SAFETY: the line above initialized the first `KIB.len()` bytes of the
      // spare.
      unsafe { lease.commit(black_box(KIB.len())) }.unwrap();
      lease.clear();
    });
  });

  group.bench_function("consume", |b| {
    let mut lease = pool.checkout(16 * 1024).unwrap();
    lease.extend_from_slice(&KIB).unwrap();
    b.iter(|| {
      lease.consume(black_box(1)).unwrap();
      if lease.is_empty() {
        lease.extend_from_slice(&KIB).unwrap();
      }
    });
  });

  group.bench_function("compact_1k", |b| {
    let mut lease = pool.checkout(16 * 1024).unwrap();
    b.iter(|| {
      lease.extend_from_slice(&KIB).unwrap();
      lease.extend_from_slice(&KIB).unwrap();
      lease.consume(KIB.len()).unwrap();
      lease.compact();
      lease.clear();
    });
  });

  let wiping = HeapBufPool::new().with_zeroize_on_return(true);
  group.bench_function("wipe_return_16k_1k_written", |b| {
    b.iter(|| {
      let mut lease = wiping.checkout(black_box(16 * 1024)).unwrap();
      lease.extend_from_slice(&KIB).unwrap();
      drop(lease);
    });
  });

  group.bench_function("relocate_16k_to_64k", |b| {
    b.iter_batched(
      || {
        let mut lease = pool.checkout(16 * 1024).unwrap();
        lease.extend_from_slice(&KIB).unwrap();
        lease
      },
      |lease| lease.relocate(black_box(64 * 1024)).unwrap(),
      BatchSize::SmallInput,
    );
  });

  group.finish();
}

fn churn(c: &mut Criterion) {
  let pool = HeapBufPool::new();
  c.bench_function("churn/heap/64_outstanding", |b| {
    let mut leases: Vec<HeapLease> = (0..64).map(|_| pool.checkout(4096).unwrap()).collect();
    // xorshift64, from a fixed seed, so every run returns the same order.
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    b.iter(|| {
      state ^= state << 13;
      state ^= state >> 7;
      state ^= state << 17;
      let index = usize::try_from(state % 64).unwrap();
      drop(leases.swap_remove(index));
      leases.push(pool.checkout(black_box(4096)).unwrap());
    });
  });
}

fn slab_checkouts(c: &mut Criterion) {
  let pool = LocalSlabPool::new(PoolConfig::new()).unwrap();
  let mut group = c.benchmark_group("checkout_return/slab");
  for len in [4096_usize, 16_384, 65_536, 262_144] {
    let class = pool.class_for(len).unwrap();
    group.bench_with_input(BenchmarkId::from_parameter(len), &class, |b, &class| {
      b.iter(|| drop(black_box(pool.checkout_class(black_box(class)).unwrap())));
    });
  }
  group.finish();
  let mut group = c.benchmark_group("checkout_scan/slab");
  for len in [100_usize, 16_384, 262_144] {
    group.bench_with_input(BenchmarkId::from_parameter(len), &len, |b, &len| {
      b.iter(|| drop(black_box(pool.checkout(black_box(len)).unwrap())));
    });
  }
  group.finish();
  c.bench_function("checkout_fallback/slab/oversize_300k", |b| {
    b.iter(|| drop(black_box(pool.checkout(black_box(300_000)).unwrap())));
  });
}

fn slab_window(c: &mut Criterion) {
  let pool = LocalSlabPool::new(PoolConfig::new()).unwrap();
  let mut group = c.benchmark_group("window/slab");
  group.bench_function("commit_1k", |b| {
    let mut lease = pool.checkout(16 * 1024).unwrap();
    b.iter(|| {
      lease.spare_mut()[..KIB.len()].write_copy_of_slice(&KIB);
      // SAFETY: the line above initialized the first `KIB.len()` bytes of the
      // spare.
      unsafe { lease.commit(black_box(KIB.len())) }.unwrap();
      lease.clear();
    });
  });
  group.bench_function("consume", |b| {
    let mut lease = pool.checkout(16 * 1024).unwrap();
    lease.extend_from_slice(&KIB).unwrap();
    b.iter(|| {
      lease.consume(black_box(1)).unwrap();
      if lease.is_empty() {
        lease.extend_from_slice(&KIB).unwrap();
      }
    });
  });
  group.bench_function("compact_1k", |b| {
    let mut lease = pool.checkout(16 * 1024).unwrap();
    b.iter(|| {
      lease.extend_from_slice(&KIB).unwrap();
      lease.extend_from_slice(&KIB).unwrap();
      lease.consume(KIB.len()).unwrap();
      lease.compact();
      lease.clear();
    });
  });
  let wiping = LocalSlabPool::new(PoolConfig::new().with_zeroize_on_return(true)).unwrap();
  group.bench_function("wipe_return_16k_1k_written", |b| {
    b.iter(|| {
      let mut lease = wiping.checkout(black_box(16 * 1024)).unwrap();
      lease.extend_from_slice(&KIB).unwrap();
      drop(lease);
    });
  });
  group.bench_function("relocate_16k_to_64k", |b| {
    b.iter_batched(
      || {
        let mut lease = pool.checkout(16 * 1024).unwrap();
        lease.extend_from_slice(&KIB).unwrap();
        lease
      },
      |lease| lease.relocate(black_box(64 * 1024)).unwrap(),
      BatchSize::SmallInput,
    );
  });
  group.finish();
}

fn slab_churn(c: &mut Criterion) {
  let pool = LocalSlabPool::new(PoolConfig::new()).unwrap();
  c.bench_function("churn/slab/64_outstanding", |b| {
    let mut leases: Vec<SlabLease> = (0..64).map(|_| pool.checkout(4096).unwrap()).collect();
    // xorshift64, from the heap's seed, so both return the same order.
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    b.iter(|| {
      state ^= state << 13;
      state ^= state >> 7;
      state ^= state << 17;
      let index = usize::try_from(state % 64).unwrap();
      drop(leases.swap_remove(index));
      leases.push(pool.checkout(black_box(4096)).unwrap());
    });
  });
}

fn retained(c: &mut Criterion) {
  let mut subject = RetainedBufs::new(1);
  c.bench_function("checkout_return/retained/16384", |b| {
    b.iter(|| {
      let lease = subject.take(0, Dir::Rx, RX_LEN);
      subject.give(0, Dir::Rx, black_box(lease));
    });
  });
}

fn rc(c: &mut Criterion) {
  let rc = Rc::new(0_u64);
  c.bench_function("rc/clone_drop", |b| {
    b.iter(|| drop(black_box(Rc::clone(&rc))));
  });
}

criterion_group!(
  benches,
  checkout_return,
  window,
  churn,
  slab_checkouts,
  slab_window,
  slab_churn,
  retained,
  rc
);
criterion_main!(benches);
