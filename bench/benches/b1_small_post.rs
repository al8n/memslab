//! B1, a small POST: a 200-byte request encoded into a TX lease, a 400-byte
//! response read into an RX lease, both consumed and given back, for each
//! subject.

use criterion::{Criterion, criterion_group, criterion_main};
use memslab::{HeapBufPool, LocalSlabPool, PoolConfig};
use memslab_bench::{BenchPool, HeapSubject, RetainedBufs, SlabSubject, small_post};

fn subject<P: BenchPool>(c: &mut Criterion, mut pool: P) {
  c.bench_function(&format!("small_post/{}", P::NAME), |b| {
    b.iter(|| small_post(&mut pool, 0));
  });
}

fn small_posts(c: &mut Criterion) {
  subject(c, RetainedBufs::new(1));
  subject(c, HeapSubject(HeapBufPool::new()));
  subject(
    c,
    SlabSubject::new(LocalSlabPool::new(PoolConfig::new()).unwrap()),
  );
}

criterion_group!(benches, small_posts);
criterion_main!(benches);
