//! [`LocalVecCache`] benchmark: `take`/`recycle` (with and without wipe)
//! and V8's two-in-flight cycle against a `Vec::with_capacity` per call.

use std::{collections::VecDeque, hint::black_box};

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use memslab::{InFlightVec, LocalVecCache, Recycled, VecCacheConfig};

const KIB: [u8; 1024] = [0x5A; 1024];
const CAPS: [usize; 2] = [16_384, 81_945];

fn bench_vec_cache(c: &mut Criterion) {
  let mut take_recycle = c.benchmark_group("vec_cache/take_recycle");
  for cap in CAPS {
    let cache = LocalVecCache::new(VecCacheConfig::new(4, cap)).expect("cache builds");
    take_recycle.bench_with_input(BenchmarkId::from_parameter(cap), &cap, |b, _| {
      b.iter(|| {
        let mut v = cache.take().expect("cache non-empty");
        v.extend_from_slice(&KIB);
        let _ = black_box(cache.recycle(v));
      });
    });
  }
  take_recycle.finish();

  let mut take_recycle_wipe = c.benchmark_group("vec_cache/take_recycle_wipe");
  for cap in CAPS {
    let cache = LocalVecCache::new(VecCacheConfig::new(4, cap).with_zeroize_on_return(true))
      .expect("cache builds");
    take_recycle_wipe.bench_with_input(BenchmarkId::from_parameter(cap), &cap, |b, _| {
      b.iter(|| {
        let mut v = cache.take().expect("cache non-empty");
        v.extend_from_slice(&KIB);
        let _ = black_box(cache.recycle(v));
      });
    });
  }
  take_recycle_wipe.finish();

  let mut vec_per_call = c.benchmark_group("vec_cache/vec_per_call");
  for cap in CAPS {
    vec_per_call.bench_with_input(BenchmarkId::from_parameter(cap), &cap, |b, &cap| {
      b.iter(|| {
        let mut v = Vec::with_capacity(black_box(cap));
        v.extend_from_slice(&KIB);
        black_box(v.len());
      });
    });
  }
  vec_per_call.finish();

  let mut two_in_flight = c.benchmark_group("vec_cache/two_in_flight");
  for cap in CAPS {
    let cache = LocalVecCache::new(VecCacheConfig::new(4, cap)).expect("cache builds");
    let mut queue: VecDeque<InFlightVec> = VecDeque::with_capacity(4);
    two_in_flight.bench_with_input(BenchmarkId::from_parameter(cap), &cap, |b, _| {
      b.iter(|| {
        let mut v = cache.take().expect("cache non-empty with 2 in flight");
        v.reserve(2048);
        v.extend(std::iter::repeat_n(0x5A, 2048));
        queue.push_back(InFlightVec::new(v));
        while queue.len() > 2 {
          let done = queue.pop_front().expect("queue non-empty").complete();
          assert_eq!(cache.recycle(done), Recycled::Cached);
        }
      });
    });
    while let Some(held) = queue.pop_front() {
      assert_eq!(cache.recycle(held.complete()), Recycled::Cached);
    }
  }
  two_in_flight.finish();
}

criterion_group!(benches, bench_vec_cache);
criterion_main!(benches);
