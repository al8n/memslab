//! The kernel that this process runs on.
//!
//! # The capsule
//!
//! Each `unsafe` operation is one system call in a block of its own. What makes
//! a call sound is the contract of the trait's method, or is said at the block.

use core::{
  ffi::{c_int, c_void},
  mem::{MaybeUninit, size_of},
  ptr,
  ptr::NonNull,
  time::Duration,
};
use std::{
  net::Shutdown,
  os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
};

use rustix::{
  event::{EventfdFlags, eventfd},
  io::{Errno, read},
  io_uring::{
    IORING_OFF_SQ_RING, IORING_OFF_SQES, IoringEnterFlags, IoringRegisterOp, io_uring_enter,
    io_uring_enter_arg, io_uring_getevents_arg, io_uring_params, io_uring_ptr, io_uring_register,
    io_uring_setup,
  },
  mm::{MapFlags, ProtFlags, mmap, munmap},
  net, param,
  process::{Resource, getrlimit},
  thread::{CpuSet, sched_getaffinity},
};

use super::{Area, Kernel};

/// The kernel that this process runs on.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Linux;

/// The longest wait that is asked for: 136 years. Linux 6.1 and 6.6 add a wait
/// to the clock without a check, so that one near the end of the range wraps
/// and is over at once.
const LONGEST_WAIT: u64 = u32::MAX as u64;

/// A wait as the kernel reads it, on machines of every width
/// (`__kernel_timespec`). The type of rustix is shorter on a 32-bit machine
/// where rustix goes through libc.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct Timespec {
  seconds: i64,
  nanoseconds: i64,
}

impl Timespec {
  #[inline]
  fn new(wait: Duration) -> Self {
    Self {
      // The cast does not change the value, which is below 2^32.
      seconds: wait.as_secs().min(LONGEST_WAIT) as i64,
      nanoseconds: i64::from(wait.subsec_nanos()),
    }
  }
}

impl Kernel for Linux {
  type Fd = OwnedFd;

  #[inline]
  fn number(&self, fd: &OwnedFd) -> RawFd {
    fd.as_raw_fd()
  }

  #[inline]
  fn setup(&self, entries: u32, params: &mut io_uring_params) -> Result<OwnedFd, Errno> {
    // SAFETY: the call reads and writes `params` alone. Its one condition is
    // about `ATTACH_WQ`, which the setup never sets.
    unsafe { io_uring_setup(entries, params) }
  }

  #[inline]
  fn map(&self, ring: &OwnedFd, area: Area, len: usize) -> Result<NonNull<u8>, Errno> {
    let offset = match area {
      Area::Queues => IORING_OFF_SQ_RING,
      Area::Entries => IORING_OFF_SQES,
    };
    // SAFETY: the address is null, so the mapping replaces nothing.
    let at = unsafe {
      mmap(
        ptr::null_mut(),
        len,
        ProtFlags::READ | ProtFlags::WRITE,
        MapFlags::SHARED | MapFlags::POPULATE,
        ring,
        offset,
      )
    }?;
    NonNull::new(at.cast()).ok_or(Errno::FAULT)
  }

  #[inline]
  unsafe fn unmap(&self, at: NonNull<u8>, len: usize) {
    // SAFETY: the caller gives back a whole mapping, once. If the call fails,
    // the memory stays mapped, which harms nobody.
    let _ = unsafe { munmap(at.as_ptr().cast(), len) };
  }

  #[inline]
  unsafe fn register(
    &self,
    ring: &OwnedFd,
    op: IoringRegisterOp,
    arg: *mut c_void,
    count: u32,
  ) -> Result<u32, Errno> {
    // SAFETY: the caller's.
    unsafe { io_uring_register(ring, op, arg, count) }
  }

  #[inline]
  unsafe fn enter(
    &self,
    ring: &OwnedFd,
    submit: u32,
    at_least: u32,
    flags: IoringEnterFlags,
    within: Option<Duration>,
  ) -> Result<u32, Errno> {
    let Some(within) = within else {
      // SAFETY: the caller's.
      return unsafe { io_uring_enter(ring, submit, at_least, flags) };
    };
    let within = Timespec::new(within);
    let arg = io_uring_getevents_arg {
      ts: io_uring_ptr::new(ptr::from_ref(&within).cast_mut().cast()),
      ..io_uring_getevents_arg::default()
    };
    // SAFETY: the caller's. The kernel reads `arg`, and `within` through it,
    // before the call returns. There is no signal mask in it.
    unsafe {
      io_uring_enter_arg(
        ring,
        submit,
        at_least,
        flags | IoringEnterFlags::EXT_ARG,
        Some(&arg),
      )
    }
  }

  #[inline]
  fn affinity(&self) -> Result<CpuSet, Errno> {
    sched_getaffinity(None)
  }

  #[inline]
  fn descriptor_limit(&self) -> Option<u64> {
    getrlimit(Resource::Nofile).current
  }

  #[inline]
  fn counter(&self) -> Result<OwnedFd, Errno> {
    eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)
  }

  #[inline]
  fn take(&self, counter: &OwnedFd) -> Result<u64, Errno> {
    let mut count = [0; 8];
    read(counter, &mut count)?;
    Ok(u64::from_ne_bytes(count))
  }

  #[inline]
  fn now(&self) -> u64 {
    let mut now = MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: the call writes one `timespec`, to memory that is there for it.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, now.as_mut_ptr()) } != 0 {
      // It does not fail for this clock. A failure would count as the end of
      // time, so that whoever waits for a moment stops waiting.
      return u64::MAX;
    }
    // SAFETY: the call succeeded, so it has written the whole value.
    let now = unsafe { now.assume_init() };
    // Neither part is negative.
    (now.tv_sec as u64)
      .saturating_mul(1_000_000_000)
      .saturating_add(now.tv_nsec as u64)
  }

  #[inline]
  fn page_size(&self) -> usize {
    param::page_size()
  }

  #[inline]
  fn is_tcp(&self, fd: &OwnedFd) -> bool {
    let mut protocol: c_int = 0;
    let mut len = size_of::<c_int>() as libc::socklen_t;
    // SAFETY: the call writes the protocol, which is one `c_int`, and its length,
    // to memory that is there for them.
    let answer = unsafe {
      libc::getsockopt(
        fd.as_raw_fd(),
        libc::SOL_SOCKET,
        libc::SO_PROTOCOL,
        ptr::from_mut(&mut protocol).cast::<c_void>(),
        ptr::from_mut(&mut len),
      )
    };
    answer == 0 && protocol == libc::IPPROTO_TCP
  }

  #[inline]
  fn shutdown(&self, fd: &OwnedFd, how: Shutdown) -> Result<(), Errno> {
    let how = match how {
      Shutdown::Read => net::Shutdown::Read,
      Shutdown::Write => net::Shutdown::Write,
      Shutdown::Both => net::Shutdown::Both,
    };
    net::shutdown(fd, how)
  }

  #[inline]
  unsafe fn own(&self, number: RawFd) -> OwnedFd {
    // SAFETY: the caller's.
    unsafe { OwnedFd::from_raw_fd(number) }
  }
}
