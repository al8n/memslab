//! The errors. Each one says what is missing, what the system answered, or
//! which number is out of range.

use core::fmt;
use std::io;

use rustix::io::Errno;

/// An error of the operating system: one of the numbers that `errno(3)` lists.
///
/// It turns into an [`io::Error`] with `?`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OsError(i32);

impl OsError {
  #[inline]
  pub(crate) const fn new(errno: Errno) -> Self {
    Self(errno.raw_os_error())
  }

  /// The number.
  #[inline]
  pub const fn raw_os_error(self) -> i32 {
    self.0
  }

  /// What kind of error the number stands for.
  #[inline]
  pub fn kind(self) -> io::ErrorKind {
    io::Error::from(self).kind()
  }
}

impl From<OsError> for io::Error {
  #[inline]
  fn from(error: OsError) -> Self {
    Self::from_raw_os_error(error.0)
  }
}

impl fmt::Display for OsError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(&io::Error::from(*self), f)
  }
}

impl core::error::Error for OsError {}

/// Why no ring could be created.
///
/// A refusal is ordinary, and no reason to stop: a program then falls back on
/// another way to wait for its sockets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SetupError {
  /// The configuration asks for something that no ring can have.
  #[error("{0}")]
  Config(RingConfigError),
  /// The allocator refused one of the ring's tables.
  #[error("{0}")]
  Memory(OutOfMemory),
  /// The process may not have as many descriptors open as the ring has places
  /// for sockets.
  #[error("{0}")]
  Descriptors(DescriptorLimit),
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
  /// The operation that receives.
  Receive,
  /// The operation that accepts a connection.
  Accept,
  /// The operation that sends.
  Send,
  /// The operation that connects.
  Connect,
}

impl fmt::Display for Need {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(match self {
      Self::OneMapping => "one mapping for both queues",
      Self::KeptCompletions => "room for completions beyond the queue",
      Self::TimedWait => "a wait with a time limit",
      Self::Poll => "the poll operation",
      Self::Cancel => "the cancel operation",
      Self::Receive => "the receive operation",
      Self::Accept => "the accept operation",
      Self::Send => "the send operation",
      Self::Connect => "the connect operation",
    })
  }
}

/// The payload of [`SetupError::System`]: which step failed, and what the
/// system answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemRefused {
  step: Step,
  error: OsError,
}

impl SystemRefused {
  /// `step`, refused with `errno`.
  #[inline]
  pub(crate) const fn new(step: Step, errno: Errno) -> Self {
    let error = OsError::new(errno);
    Self { step, error }
  }

  /// The step that failed.
  #[inline]
  pub const fn step(&self) -> Step {
    self.step
  }

  /// The system's answer.
  #[inline]
  pub const fn error(&self) -> OsError {
    self.error
  }
}

impl fmt::Display for SystemRefused {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "the system refused {}: {}", self.step, self.error)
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
  /// Telling the kernel where the receive buffers will be lent.
  RegisterBuffers,
  /// Creating the counter that lets another thread wake the ring.
  Waker,
}

impl fmt::Display for Step {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(match self {
      Self::Create => "to create the ring",
      Self::Map => "to map the ring's queues",
      Self::Probe => "to list the ring's operations",
      Self::LimitWorkers => "to limit the ring's worker threads",
      Self::RegisterBuffers => "to register the ring's receive buffers",
      Self::Waker => "to create the ring's waker",
    })
  }
}

/// Why a [`RingConfig`](crate::RingConfig) was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RingConfigError {
  /// A ring without operations.
  #[error("a ring needs at least one operation")]
  NoOps,
  /// A ring without sockets.
  #[error("a ring needs at least one socket")]
  NoSockets,
  /// More than 131,072 sockets. No ring has operations for so many.
  #[error("{0} sockets: more than 131072")]
  TooManySockets(u32),
  /// The receive buffers of a size class are not a power of two up to 32,768.
  #[error("{0} receive buffers for each size class: not a power of two up to 32768")]
  Rx(u32),
  /// The submission queue is empty, or longer than 32,768.
  #[error("a submission queue of {0}: not between 1 and 32768")]
  Sq(u32),
  /// More completions could wait at once than the kernel's largest queue holds.
  #[error("{0}")]
  Completions(TooManyCompletions),
}

/// The payload of [`RingConfigError::Completions`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooManyCompletions {
  needed: u64,
  allowed: u32,
}

impl TooManyCompletions {
  #[inline]
  pub(crate) const fn new(needed: u64, allowed: u32) -> Self {
    Self { needed, allowed }
  }

  /// How many completions could wait at once: one for each operation, and one
  /// for each receive buffer of every size class.
  #[inline]
  pub const fn needed(&self) -> u64 {
    self.needed
  }

  /// How many the kernel's largest queue holds.
  #[inline]
  pub const fn allowed(&self) -> u32 {
    self.allowed
  }
}

impl fmt::Display for TooManyCompletions {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(
      f,
      "{} completions could wait at once, and the kernel's queue holds {}",
      self.needed, self.allowed
    )
  }
}

/// The payload of [`SetupError::Memory`]: an allocation that was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutOfMemory {
  bytes: usize,
}

impl OutOfMemory {
  #[inline]
  pub(crate) const fn new(bytes: usize) -> Self {
    Self { bytes }
  }

  /// The bytes asked of the allocator.
  #[inline]
  pub const fn bytes(&self) -> usize {
    self.bytes
  }
}

impl fmt::Display for OutOfMemory {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "the allocator refused {} bytes", self.bytes)
  }
}

/// The payload of [`SetupError::Descriptors`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DescriptorLimit {
  needed: u32,
  allowed: u64,
}

impl DescriptorLimit {
  #[inline]
  pub(crate) const fn new(needed: u32, allowed: u64) -> Self {
    Self { needed, allowed }
  }

  /// How many sockets the ring has places for.
  #[inline]
  pub const fn needed(&self) -> u32 {
    self.needed
  }

  /// How many descriptors the process may have open, sockets or not:
  /// `RLIMIT_NOFILE`.
  #[inline]
  pub const fn allowed(&self) -> u64 {
    self.allowed
  }
}

impl fmt::Display for DescriptorLimit {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(
      f,
      "{} sockets, and RLIMIT_NOFILE allows this process {} descriptors in all",
      self.needed, self.allowed
    )
  }
}

/// Why the ring did not take something on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SubmitError {
  /// Every operation, or every socket, that the ring has room for is in use.
  #[error("the ring is full")]
  Full,
  /// The handle names no open socket of this ring.
  #[error("not an open socket of this ring")]
  UnknownSocket,
  /// The receive pool of this ring has no such size class.
  #[error("not a size class of this ring's receive pool")]
  UnknownClass,
  /// The socket receives already. Two receives at once could hand its bytes over
  /// in either order.
  #[error("the socket receives already")]
  RecvInFlight,
  /// The socket sends already. The kernel could mix the bytes of two sends.
  #[error("the socket sends already")]
  SendInFlight,
}

/// A refusal that gives back what the ring did not take.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct Refused<T> {
  error: SubmitError,
  value: T,
}

impl<T> Refused<T> {
  #[inline]
  pub(crate) const fn new(error: SubmitError, value: T) -> Self {
    Self { error, value }
  }

  /// Why the ring refused.
  #[inline]
  pub const fn error(&self) -> SubmitError {
    self.error
  }

  /// What the ring was given.
  #[inline]
  pub fn into_inner(self) -> T {
    self.value
  }
}

/// The handle names no open socket of this ring: it was closed, or belongs to
/// another ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("not an open socket of this ring")]
pub struct UnknownSocket;

/// Why a socket was not shut down.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ShutdownError {
  /// The handle names no open socket of this ring.
  #[error("not an open socket of this ring")]
  UnknownSocket,
  /// The system refused.
  #[error("the system refused to shut the socket down: {0}")]
  Refused(OsError),
}

/// Why a turn failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TurnError {
  /// Nobody knows any more what the kernel still uses. Either it had no memory
  /// left, and has lost a completion. Or an earlier call to the ring has panicked.
  /// Or a completion says what no kernel should say: that a receive buffer was
  /// filled which the kernel cannot have had, or with more than it holds, or that
  /// more bytes were sent than there were.
  ///
  /// The ring does nothing more, and every later turn says the same. If it was a lost
  /// completion, [`next_event`](crate::Ring::next_event) still reads the others.
  /// Dropping the ring leaks what the kernel may still use.
  #[error("nobody knows any more what the kernel has")]
  Lost,
  /// The kernel refused the call.
  ///
  /// `EAGAIN` and `ENOMEM` say that it lacked memory. Nothing is lost, and
  /// another turn asks again. **Every other error is for good:** the next turn
  /// only gets it once more. The [kinds](OsError::kind) of the two are
  /// [`WouldBlock`](io::ErrorKind::WouldBlock) and
  /// [`OutOfMemory`](io::ErrorKind::OutOfMemory).
  #[error("the kernel refused to go on: {0}")]
  Refused(OsError),
}

#[cfg(test)]
mod tests;
