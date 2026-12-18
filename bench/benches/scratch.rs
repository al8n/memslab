//! [`ScratchSlab`] benchmark: `scope` and `take` (with and without wipe) and
//! `try_borrow` against a `Vec` allocated and filled per call.

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use memslab::ScratchSlab;

const SLAB_LEN: usize = 32 << 10;
const SIZES: [usize; 3] = [256, 4096, 32_768];

fn bench_scratch(c: &mut Criterion) {
  let mut slab = ScratchSlab::new(SLAB_LEN).expect("32 KiB scratch builds");
  let mut scope_group = c.benchmark_group("scratch/scope_take");
  for n in SIZES {
    scope_group.bench_with_input(BenchmarkId::from_parameter(n), &n, |b, &n| {
      b.iter(|| {
        let mut scope = slab.scope();
        let slice = scope.take(black_box(n)).expect("n fits 32 KiB");
        slice.fill(0x5A);
        black_box(slice.len());
      });
    });
  }
  scope_group.finish();

  let mut wiping = ScratchSlab::new(SLAB_LEN)
    .expect("32 KiB scratch builds")
    .with_wipe(true);
  let mut wipe_group = c.benchmark_group("scratch/scope_take_wipe");
  for n in SIZES {
    wipe_group.bench_with_input(BenchmarkId::from_parameter(n), &n, |b, &n| {
      b.iter(|| {
        let mut scope = wiping.scope();
        let slice = scope.take(black_box(n)).expect("n fits 32 KiB");
        slice.fill(0x5A);
        black_box(slice.len());
      });
    });
  }
  wipe_group.finish();

  let mut borrow_group = c.benchmark_group("scratch/try_borrow_take");
  for n in SIZES {
    borrow_group.bench_with_input(BenchmarkId::from_parameter(n), &n, |b, &n| {
      b.iter(|| {
        let mut guard = slab.try_borrow().expect("unborrowed");
        let mut scope = guard.scope();
        let slice = scope.take(black_box(n)).expect("n fits 32 KiB");
        slice.fill(0x5A);
        black_box(slice.len());
      });
    });
  }
  borrow_group.finish();

  let mut vec_group = c.benchmark_group("scratch/vec_per_call");
  for n in SIZES {
    vec_group.bench_with_input(BenchmarkId::from_parameter(n), &n, |b, &n| {
      b.iter(|| {
        let mut v = vec![0_u8; black_box(n)];
        v.fill(0x5A);
        black_box(v.len());
      });
    });
  }
  vec_group.finish();
}

criterion_group!(benches, bench_scratch);
criterion_main!(benches);
