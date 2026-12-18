//! The slab pool (design §2.5, §2.6 and §3): one arena of fixed-size slots
//! per size class, and leases over those slots.
//!
//! - `arena.rs` is a capsule (design §4): the arenas, their free stacks, and
//!   the affine `Slot` (U1, U2, U3, U3a and U12).
//! - `lease.rs` is a capsule: `PoolInner`, and `SlabLease`'s window (U0, U4a,
//!   U4 to U9, and U11).
//! - `pool.rs` is safe code: `LocalSlabPool`, `ClassStats`, and the fallback
//!   policy.

#[allow(unsafe_code)]
mod arena;

#[allow(unsafe_code)]
mod lease;

mod pool;

pub use lease::SlabLease;
pub use pool::{__build_arenas_and_drop, ClassStats, LocalSlabPool};
