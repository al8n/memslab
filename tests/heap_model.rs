//! `HeapLease` against the window model of `support/window_model.rs`, over
//! scripts of window operations.
#![cfg(any(feature = "std", feature = "alloc"))]

#[path = "support/window_model.rs"]
mod window_model;

use memslab::HeapBufPool;
use proptest::prelude::*;
use window_model::{checkout_case, op, run};

/// The pool's limit on one allocation, as `with_max_len` takes it.
const MAX_LEN: u32 = 65_536;

/// A relocation above the limit is refused with the limit.
fn refused(needed: usize) -> Option<(usize, usize)> {
  let limit = MAX_LEN as usize;
  (needed > limit).then_some((needed, limit))
}

proptest! {
  #[test]
  fn heap_lease_matches_the_model(
    zeroize in any::<bool>(),
    first in 0_usize..=1024,
    ops in prop::collection::vec(op(), 1..=64),
  ) {
    let pool = HeapBufPool::new()
      .with_zeroize_on_return(zeroize)
      .with_max_len(MAX_LEN);
    run(&pool, MAX_LEN as usize, first, &ops, &refused)?;
  }

  #[test]
  fn checkout_capacity_is_at_least_the_request(min_len in 0_usize..=70_000) {
    let pool = HeapBufPool::new().with_max_len(MAX_LEN);
    checkout_case(&pool, MAX_LEN as usize, min_len)?;
  }
}
