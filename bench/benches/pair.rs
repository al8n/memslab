//! G1's instruction count: `g1_checkout_class_and_return`, run N times, for
//! callgrind's `--toggle-collect`. N is the first numeric argument, by default
//! 1 000 000; every other argument, cargo's `--bench` among them, is ignored.

use std::hint::black_box;

use memslab::{LocalSlabPool, PoolConfig, SizeClass};

/// One `checkout_class` and its return: G1's pair.
#[inline(never)]
fn g1_checkout_class_and_return(pool: &LocalSlabPool, class: SizeClass) {
  drop(black_box(pool.checkout_class(class).expect("a free slot")));
}

fn main() {
  let times = std::env::args()
    .skip(1)
    .find_map(|arg| arg.parse::<u64>().ok())
    .unwrap_or(1_000_000);
  let pool = LocalSlabPool::new(PoolConfig::new()).expect("the default pool builds");
  let class = pool.class_for(16 * 1024).expect("a class holds 16 KiB");
  for _ in 0..times {
    g1_checkout_class_and_return(black_box(&pool), black_box(class));
  }
  println!("{times} checkout_class and return pairs");
}
