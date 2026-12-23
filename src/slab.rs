//! The slab pool (design §2.5, §2.6 and §3): one arena of fixed-size slots
//! per size class, and leases over those slots.
//!
//! - `mapped.rs` and `allocated.rs` are capsules (design §4), of which each
//!   build has one, under the name `memory`: the arenas' `Memory`, from the
//!   system (U13 to U17) or from the global allocator (U1 and U2).
//! - `pages.rs` is safe code: which pages `trim` gives back, and `Trimmed`.
//! - `arena.rs` is a capsule: the arenas, their free stacks, and the affine
//!   `Slot` (U2, U3, U3a, U12, U16 and U18).
//! - `lease.rs` is a capsule: `PoolInner`, and `SlabLease`'s window (U0, U4a,
//!   U4 to U9, and U11). Its part `lease/shared.rs` has the readers of a slot that
//!   is shared (U20 and U21).
//! - `pool.rs` is safe code: `LocalSlabPool`, `ClassStats`, and the fallback
//!   policy.
//!
//! # What `Memory` promises
//!
//! `arena.rs`'s proofs rest on these, which both memory modules keep:
//! - M1: from `new` until `release`, `[base(), base() + len())` is one live
//!   allocation, valid for reads and writes, which nothing else uses. Its
//!   bytes may be uninitialized;
//! - M2: `len()` is at least the size that was asked for, and `base()` is a
//!   multiple of the alignment that was asked for;
//! - M3: `discard` changes no byte outside the pages it was given, and no
//!   other method writes the arena.

// Under miri, which cannot run the system calls, and under a cfg of CI's, the
// arenas come from the global allocator on Linux too.
#[cfg(all(
  feature = "std",
  target_os = "linux",
  not(miri),
  not(memslab_heap_arenas)
))]
#[allow(unsafe_code)]
mod mapped;
#[cfg(all(
  feature = "std",
  target_os = "linux",
  not(miri),
  not(memslab_heap_arenas)
))]
use mapped as memory;

#[cfg(not(all(
  feature = "std",
  target_os = "linux",
  not(miri),
  not(memslab_heap_arenas)
)))]
#[allow(unsafe_code)]
mod allocated;
#[cfg(not(all(
  feature = "std",
  target_os = "linux",
  not(miri),
  not(memslab_heap_arenas)
)))]
use allocated as memory;

mod pages;

#[allow(unsafe_code)]
mod arena;

#[allow(unsafe_code)]
mod lease;

mod pool;

pub use lease::{SharedLease, SlabLease};
pub use pages::Trimmed;
pub use pool::{__build_arenas_and_drop, ClassStats, LocalSlabPool};
