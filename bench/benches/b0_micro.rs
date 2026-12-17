//! B0, the micro operations of the heap subject, beside a bare `Rc` pair:
//!
//! - `checkout_return/heap/{len}`: a checkout and its return;
//! - `window/heap/*`: the window operations;
//! - `churn/heap/64_outstanding`: 64 leases out, one returned in a seeded
//!   random order and replaced;
//! - `rc/clone_drop`: an `Rc` clone and its drop, the floor the slab pool's
//!   lease pays on top of its pop and push.

use std::{hint::black_box, rc::Rc};

use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use memslab::{HeapBufPool, HeapLease};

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

fn rc(c: &mut Criterion) {
  let rc = Rc::new(0_u64);
  c.bench_function("rc/clone_drop", |b| {
    b.iter(|| drop(black_box(Rc::clone(&rc))));
  });
}

criterion_group!(benches, checkout_return, window, churn, rc);
criterion_main!(benches);
