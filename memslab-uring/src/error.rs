//! The errors. Each one says what is missing, or what the system answered.

use core::fmt;

use rustix::io::Errno;

/// Why no ring could be created.
///
/// A refusal is ordinary, and no reason to stop: a program then falls back on
/// another way to wait for its sockets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SetupError {
  /// The kernel has no io_uring: it is too old, or was built without it.
  #[error("this kernel has no io_uring")]
  Unsupported,
  /// The kernel has io_uring, and this process may not use it. The setting
  /// `kernel.io_uring_disabled`, a seccomp filter such as Docker's default
  /// profile, or a security module forbids it.
  #[error("this process may not use io_uring")]
  Forbidden,
  /// The kernel's io_uring is older than Linux 6.1, the first release that runs
  /// all of a ring's work on the ring's own thread.
  #[error("io_uring is older than that of Linux 6.1")]
  TooOld,
  /// The kernel is new enough, and lacks something that the ring needs.
  #[error("the kernel's io_uring lacks {0}")]
  Missing(Need),
  /// The queues do not lie where the kernel says they do.
  #[error("the kernel describes its queues in a way that this crate does not understand")]
  Layout,
  /// The system refused one step of the setup.
  #[error("{0}")]
  System(SystemRefused),
}

/// The payload of [`SetupError::Missing`]: something that every kernel from
/// Linux 6.1 on has, unless somebody took it out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Need {
  /// Both queues in one mapping.
  OneMapping,
  /// A completion that finds the queue full is kept, not dropped.
  KeptCompletions,
  /// A wait with a time limit.
  TimedWait,
  /// The operation that waits until a descriptor is ready.
  Poll,
  /// The operation that cancels another.
  Cancel,
}

impl fmt::Display for Need {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(match self {
      Self::OneMapping => "one mapping for both queues",
      Self::KeptCompletions => "room for completions beyond the queue",
      Self::TimedWait => "a wait with a time limit",
      Self::Poll => "the poll operation",
      Self::Cancel => "the cancel operation",
    })
  }
}

/// The payload of [`SetupError::System`]: which step failed, and what the
/// system answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemRefused {
  step: Step,
  errno: Errno,
}

impl SystemRefused {
  /// `step`, refused with `errno`.
  #[inline]
  pub(crate) const fn new(step: Step, errno: Errno) -> Self {
    Self { step, errno }
  }

  /// The step that failed.
  #[inline]
  pub const fn step(&self) -> Step {
    self.step
  }

  /// The system's answer.
  #[inline]
  pub const fn errno(&self) -> Errno {
    self.errno
  }
}

impl fmt::Display for SystemRefused {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "the system refused {}: {}", self.step, self.errno)
  }
}

/// One step of a ring's setup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Step {
  /// Creating the instance.
  Create,
  /// Mapping its queues.
  Map,
  /// Asking which operations there are.
  Probe,
  /// Limiting the kernel's worker threads.
  LimitWorkers,
  /// Reading which processors this thread may use.
  ReadAffinity,
  /// Keeping the kernel's worker threads on those processors.
  PinWorkers,
}

impl fmt::Display for Step {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(match self {
      Self::Create => "to create the ring",
      Self::Map => "to map the ring's queues",
      Self::Probe => "to list the ring's operations",
      Self::LimitWorkers => "to limit the ring's worker threads",
      Self::ReadAffinity => "to say which processors this thread may use",
      Self::PinWorkers => "to pin the ring's worker threads",
    })
  }
}

#[cfg(test)]
mod tests;
