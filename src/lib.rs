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

/// The default slot alignment, and the least a pool may set, in bytes.
///
/// A pool may raise its slot alignment to any larger power of two, for
/// example a direct-I/O alignment. Every slot size is a multiple of it, and
/// every slot starts on it. A heap-backed lease, which a pool's
/// [`HeapFallback`] hands out, is aligned for a `Vec<u8>` only.
pub const DEFAULT_SLOT_ALIGN: usize = 4096;

/// The most size classes one pool has.
pub const MAX_CLASSES: usize = 8;

/// The most slots one size class has: the largest provided-buffer ring that
/// io_uring accepts.
pub const MAX_SLOTS: u16 = 32_768;

mod config;
mod error;

// `unsafe` is in capsules alone: modules that say what each of their `unsafe`
// operations rests on, and keep every field that it reads to themselves.
// `ci/unsafe_allowlist.txt` lists them.

// A capsule: it declares `unsafe fn commit`, and holds the commit predicate that
// every `fill_with` relies on.
#[allow(unsafe_code)]
mod traits;

// A capsule: `Vec::set_len` behind `commit` and behind the commit predicate
// (U10), and the `commit` implementations (U11).
#[cfg(any(feature = "std", feature = "alloc"))]
#[allow(unsafe_code)]
mod heap;

// The slab pool. Its capsules are its child modules `mapped`, `allocated`,
// `arena` and `lease`.
#[cfg(any(feature = "std", feature = "alloc"))]
mod slab;

// A capsule, under the cfgs of CI's memory tools only: what the pool tells the
// tool it runs under (U12 and U19).
#[cfg(all(
  any(memslab_asan_poison, memslab_msan, memslab_memcheck),
  any(feature = "std", feature = "alloc")
))]
#[allow(unsafe_code)]
mod sanitize;

#[cfg(any(feature = "std", feature = "alloc"))]
mod scratch;
#[cfg(any(feature = "std", feature = "alloc"))]
mod vec_cache;

pub use config::{ClassSpec, HeapFallback, PoolConfig, ResolvedConfig, SizeClass, SlotId};
pub use error::{
  AllocFailed, BadAlign, BuildError, CheckoutError, ClassFault, FillError, LeaseError, LockRefused,
  NoSpace, Oversize, RelocateError, TooManyClasses, Underflow,
};
#[cfg(any(feature = "std", feature = "alloc"))]
#[cfg_attr(docsrs, doc(cfg(any(feature = "std", feature = "alloc"))))]
pub use error::{ScratchBusy, VecCacheError};
#[cfg(any(feature = "std", feature = "alloc"))]
#[cfg_attr(docsrs, doc(cfg(any(feature = "std", feature = "alloc"))))]
pub use heap::{HeapBufPool, HeapLease};
#[cfg(any(feature = "std", feature = "alloc"))]
#[cfg_attr(docsrs, doc(cfg(any(feature = "std", feature = "alloc"))))]
pub use scratch::{ScratchGuard, ScratchScope, ScratchSlab};
#[cfg(any(feature = "std", feature = "alloc"))]
#[doc(hidden)]
pub use slab::__build_arenas_and_drop;
#[cfg(any(feature = "std", feature = "alloc"))]
#[cfg_attr(docsrs, doc(cfg(any(feature = "std", feature = "alloc"))))]
pub use slab::{ClassStats, LocalSlabPool, SharedLease, SlabLease, Trimmed};
pub use traits::{BufLease, BufPool};
#[cfg(any(feature = "std", feature = "alloc"))]
#[cfg_attr(docsrs, doc(cfg(any(feature = "std", feature = "alloc"))))]
pub use vec_cache::{LocalVecCache, Recycled, VecCacheConfig, VecCacheStats};

#[cfg(test)]
mod tests;
