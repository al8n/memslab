//! `Sealable::over` wrapping an explicit allocator.

use std::{alloc::System, hint::black_box};

use memslab_seal::{OnAllocation, Sealable, exempt, seal};

#[global_allocator]
static ALLOCATOR: Sealable<System> = Sealable::over(System);

#[test]
fn sealable_over_counts_alloc_zeroed_and_realloc() {
  let mut vec = Vec::<u8>::with_capacity(black_box(16));
  vec.extend_from_slice(&[1_u8; 16]);
  let seal = seal(OnAllocation::Count).unwrap();
  assert_eq!(seal.count(), 0);
  // Growing realloc.
  vec.push(2);
  assert_eq!(seal.count(), 1);
  // Shrinking realloc.
  vec.truncate(2);
  vec.shrink_to_fit();
  assert_eq!(seal.count(), 2);
  // Alloc.
  drop(black_box(Vec::<u8>::with_capacity(black_box(64))));
  assert_eq!(seal.count(), 3);
  // Zeroed alloc.
  drop(black_box(vec![0_u8; black_box(64)]));
  assert_eq!(seal.count(), 4);
  // Exempt bypasses the seal.
  exempt(|| drop(black_box(Vec::<u8>::with_capacity(black_box(64)))));
  assert_eq!(seal.count(), 4);
  drop(black_box(vec));
  assert_eq!(seal.count(), 4);
}
