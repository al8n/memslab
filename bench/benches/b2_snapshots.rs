//! B2, a snapshot hand-off: a body of 350, 500 or 650 KiB filled by 16 KiB RX
//! reads, then handed to a `Vec` for another thread, for each subject. The
//! slab's body is above every class, so it is a heap lease, which hands its
//! buffer over without a copy.

use std::hint::black_box;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use memslab::{HeapBufPool, LocalSlabPool, PoolConfig};
use memslab_bench::{BenchPool, HeapSubject, RetainedBufs, SlabSubject, snapshot};

fn subject<P: BenchPool>(c: &mut Criterion, mut pool: P) {
  let mut group = c.benchmark_group(format!("snapshot/{}", P::NAME));
  for kib in [350_usize, 500, 650] {
    group.bench_with_input(
      BenchmarkId::from_parameter(format!("{kib}k")),
      &kib,
      |b, &kib| {
        b.iter(|| black_box(snapshot(&mut pool, kib * 1024)));
      },
    );
  }
  group.finish();
}

fn snapshots(c: &mut Criterion) {
  subject(c, RetainedBufs::new(1));
  subject(c, HeapSubject(HeapBufPool::new()));
  subject(
    c,
    SlabSubject::new(LocalSlabPool::new(PoolConfig::new()).unwrap()),
  );
}

criterion_group!(benches, snapshots);
criterion_main!(benches);
