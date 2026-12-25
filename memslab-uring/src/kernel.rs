//! What the ring asks of a kernel: one method for each system call, and
//! nothing that decides anything.
//!
//! Every choice, every offset and every retry is made on this side of the
//! trait. So the code that the tests drive over the simulated kernel is the code
//! that runs over the real one.

use core::{ffi::c_void, ptr::NonNull, time::Duration};
use std::{net::Shutdown, os::fd::RawFd};

use rustix::{
  io::Errno,
  io_uring::{IoringEnterFlags, IoringRegisterOp, io_uring_params},
  thread::CpuSet,
};

// A capsule: the system calls themselves.
#[allow(unsafe_code)]
pub(crate) mod linux;

// A capsule, of the tests alone: a kernel in user space, over the same shared
// memory.
#[cfg(any(test, memslab_uring_sim))]
#[cfg_attr(not(test), allow(dead_code))]
#[allow(unsafe_code)]
pub(crate) mod sim;

/// One of the two areas of memory that an instance shares with its kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Area {
  /// The indexes and flags of both queues, and the completion entries.
  Queues,
  /// The submission entries.
  Entries,
}

/// A kernel. A clone is another handle to the same one.
pub(crate) trait Kernel: Clone {
  /// An open descriptor, closed when it is dropped.
  type Fd;

  /// The number by which an entry names `fd`.
  fn number(&self, fd: &Self::Fd) -> RawFd;

  /// `io_uring_setup(2)`: a new instance, which belongs to the calling thread.
  fn setup(&self, entries: u32, params: &mut io_uring_params) -> Result<Self::Fd, Errno>;

  /// `mmap(2)` of the first `len` bytes of one area of an instance.
  ///
  /// The memory starts on a page. Until [`unmap`](Self::unmap) takes it back,
  /// `len` bytes from the pointer can be read and written, by this thread and by
  /// the kernel.
  fn map(&self, ring: &Self::Fd, area: Area, len: usize) -> Result<NonNull<u8>, Errno>;

  /// `munmap(2)`.
  ///
  /// # Safety
  ///
  /// `at` and `len` are those of one call to [`map`](Self::map) of this kernel.
  /// It has not been unmapped, and nothing uses the memory from now on.
  unsafe fn unmap(&self, at: NonNull<u8>, len: usize);

  /// `io_uring_register(2)`.
  ///
  /// # Safety
  ///
  /// `arg` and `count` are what `op` asks for. The memory they name can be read,
  /// and written where `op` writes, for the length of the call, and for longer
  /// if `op` keeps it.
  unsafe fn register(
    &self,
    ring: &Self::Fd,
    op: IoringRegisterOp,
    arg: *mut c_void,
    count: u32,
  ) -> Result<u32, Errno>;

  /// `io_uring_enter(2)`: offers `submit` entries, then waits until the
  /// completion queue holds `at_least` entries, or for `within`, whichever is
  /// first. Without [`GETEVENTS`](IoringEnterFlags::GETEVENTS) it does not wait.
  /// `None` waits without an end.
  ///
  /// # Safety
  ///
  /// Whatever memory an entry names that the kernel has not taken yet stays
  /// valid for what the entry's operation does with it, until that operation's
  /// last completion is there. No reference covers it meanwhile that the
  /// operation's access would break.
  unsafe fn enter(
    &self,
    ring: &Self::Fd,
    submit: u32,
    at_least: u32,
    flags: IoringEnterFlags,
    within: Option<Duration>,
  ) -> Result<u32, Errno>;

  /// `sched_getaffinity(2)`: the processors that the calling thread may use.
  fn affinity(&self) -> Result<CpuSet, Errno>;

  /// `getrlimit(2)`: how many descriptors this process may have open, or `None`
  /// for any number.
  fn descriptor_limit(&self) -> Option<u64>;

  /// `eventfd(2)`: a new counter at zero. It is ready to be read once somebody
  /// has added to it, and no call on it waits.
  fn counter(&self) -> Result<Self::Fd, Errno>;

  /// `read(2)` of a counter: what it holds, and it is back at zero.
  fn take(&self, counter: &Self::Fd) -> Result<u64, Errno>;

  /// `clock_gettime(2)`: the nanoseconds since some moment in the past. They
  /// never go back.
  fn now(&self) -> u64;

  /// The length of a page: a power of two.
  fn page_size(&self) -> usize;

  /// `getsockopt(2)`: whether `fd` is a TCP socket.
  fn is_tcp(&self, fd: &Self::Fd) -> bool;

  /// `shutdown(2)`: ends one direction of a connection, or both.
  fn shutdown(&self, fd: &Self::Fd, how: Shutdown) -> Result<(), Errno>;

  /// Takes charge of a descriptor that an operation has made.
  ///
  /// # Safety
  ///
  /// A completion that was just read has brought `number` as a new descriptor.
  /// Nobody else has it, and nobody else is told.
  unsafe fn own(&self, number: RawFd) -> Self::Fd;
}
