#![doc = include_str!("../README.md")]
#![cfg_attr(not(feature = "std"), no_std)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(docsrs, allow(unused_attributes))]
#![deny(unsafe_code)]
#![forbid(unsafe_op_in_unsafe_fn)]
#![deny(
  clippy::undocumented_unsafe_blocks,
  clippy::multiple_unsafe_ops_per_block
)]
#![cfg_attr(
  not(test),
  deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
  )
)]
#![deny(missing_docs)]

// The tier lines. `std` and `alloc` are independent tiers: the crate root names
// whichever one is on `std`, so heap code reads the same on both. Unit tests
// link the standard library in every tier.
#[cfg(all(not(feature = "std"), not(test), feature = "alloc"))]
extern crate alloc as std;

#[cfg(any(feature = "std", test))]
extern crate std;

/// The floor of a size class, and the least a heap checkout allocates, in bytes.
///
/// A request below it is served as if it asked for this many bytes, unless
/// the pool's limit on one allocation is lower still.
pub const MIN_POOLED_LEN: usize = 256;

/// The default bound on a single heap allocation, in bytes: 16 MiB.
pub const DEFAULT_MAX_HEAP_LEN: u32 = 16 << 20;

mod error;

// A capsule (design §4): it declares `unsafe fn commit`, and holds the commit
// predicate that every `fill_with` relies on.
#[allow(unsafe_code)]
mod traits;

// A capsule (design §4): `Vec::set_len` behind `commit` and behind the commit
// predicate (U10), and the `commit` implementations (U11).
#[cfg(any(feature = "std", feature = "alloc"))]
#[allow(unsafe_code)]
mod heap;

pub use error::{
  AllocFailed, CheckoutError, FillError, LeaseError, NoSpace, Oversize, RelocateError, Underflow,
};
#[cfg(any(feature = "std", feature = "alloc"))]
#[cfg_attr(docsrs, doc(cfg(any(feature = "std", feature = "alloc"))))]
pub use heap::{HeapBufPool, HeapLease};
pub use traits::{BufLease, BufPool};

#[cfg(test)]
mod tests;
