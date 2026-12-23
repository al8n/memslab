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

mod error;

// Nothing public drives an instance yet. The unit tests do.
#[cfg_attr(
  not(test),
  expect(dead_code, reason = "the ring that uses it comes next")
)]
mod entry;

// A capsule: it declares the system calls, some of which are unsafe to make.
#[cfg_attr(
  not(test),
  expect(dead_code, reason = "the ring that uses it comes next")
)]
#[allow(unsafe_code)]
mod kernel;

// A capsule: the setup, which finds the queues in the shared memory.
#[cfg_attr(
  not(test),
  expect(dead_code, reason = "the ring that uses it comes next")
)]
#[allow(unsafe_code)]
mod instance;

// A capsule: the shared memory of the two queues.
#[cfg_attr(
  not(test),
  expect(dead_code, reason = "the ring that uses it comes next")
)]
#[allow(unsafe_code)]
mod queue;

#[cfg(test)]
#[allow(unsafe_code)]
mod conformance;

pub use error::{Need, SetupError, Step, SystemRefused};
pub use rustix::io::Errno;
