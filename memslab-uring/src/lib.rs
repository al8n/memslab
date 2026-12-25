#![doc = include_str!("../README.md")]
#![cfg(target_os = "linux")]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![deny(unsafe_code)]
#![forbid(unsafe_op_in_unsafe_fn)]
#![deny(
  clippy::undocumented_unsafe_blocks,
  clippy::multiple_unsafe_ops_per_block
)]
#![cfg_attr(
  not(any(test, memslab_uring_sim)),
  deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
  )
)]
#![deny(missing_docs)]

mod config;
mod entry;
mod error;
mod list;
mod ops;
mod ring;
mod sends;
mod sockets;
mod table;

// A capsule: the fields in which the kernel finds and leaves the addresses of
// peers.
#[allow(unsafe_code)]
mod addresses;

// A capsule: the memory in which buffers are lent to the kernel.
#[allow(unsafe_code)]
mod buffers;

// A capsule: the receive buffers that the kernel has.
#[allow(unsafe_code)]
mod groups;

// A capsule: the ring's own logic, which vouches for what each entry names.
#[allow(unsafe_code)]
mod driver;

// A capsule: it declares the system calls, some of which are unsafe to make.
#[allow(unsafe_code)]
mod kernel;

// A capsule: the setup, which finds the queues in the shared memory.
#[allow(unsafe_code)]
mod instance;

// A capsule: the shared memory of the two queues.
#[allow(unsafe_code)]
mod queue;

#[cfg(test)]
#[allow(unsafe_code)]
mod conformance;

pub use config::{ResolvedRing, RingConfig};
pub use error::{
  DescriptorLimit, Need, OsError, OutOfMemory, Refused, RingConfigError, SetupError, ShutdownError,
  Step, SubmitError, SystemRefused, TooManyCompletions, TurnError, UnknownSocket,
};
pub use ring::{Event, OpId, RecvEnd, Ring, RingStats, RxBuf, Socket, Unfinished, Wait, Waker};
pub use sends::TxBuf;

/// Runs a ring over the simulated kernel through what `bytes` say. For the fuzz
/// target.
#[cfg(memslab_uring_sim)]
#[doc(hidden)]
pub fn __run_model(bytes: &[u8]) {
  driver::model::run(bytes);
}
