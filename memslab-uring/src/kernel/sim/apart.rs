//! The simulated kernel on a thread of its own.
//!
//! It takes entries as soon as it sees the tail move, and posts completions
//! while the ring's thread does something else. Nothing but the queues' own
//! indexes orders the two threads: not a lock, not a channel, and no call. So a
//! race detector sees every index that is stored without release, or loaded
//! without acquire.
//!
//! It runs `NOP` alone.

use core::{
  ffi::c_void,
  ptr::NonNull,
  sync::atomic::{AtomicBool, Ordering},
  time::Duration,
};
use std::{
  net::Shutdown,
  os::fd::RawFd,
  sync::{Arc, Mutex},
  thread::{self, JoinHandle},
};

use rustix::{
  io::Errno,
  io_uring::{
    IoringEnterFlags, IoringFeatureFlags, IoringRegisterOp, IoringSetupFlags, io_uring_params,
  },
  thread::CpuSet,
};

use super::{Block, Engine, Files, OPERATIONS, Release, near, offset, report};
use crate::{
  kernel::{Area, Kernel},
  queue::Word,
};

/// The handle that the ring's thread has.
#[derive(Clone, Debug)]
pub(crate) struct Apart(Arc<Rest>);

#[derive(Debug)]
struct Rest {
  /// Tells the kernel's thread to end.
  stop: AtomicBool,
  /// What only the ring's thread touches, and only at setup and at the end.
  held: Mutex<Held>,
}

#[derive(Debug, Default)]
struct Held {
  thread: Option<JoinHandle<Moved>>,
  /// The kernel's side, once its thread has ended.
  engine: Option<Moved>,
  areas: Option<Areas>,
}

/// Where the shared memory lies.
#[derive(Clone, Copy, Debug)]
struct Areas {
  queues: NonNull<u8>,
  queues_len: usize,
  entries: NonNull<u8>,
  entries_len: usize,
}

/// The kernel's side, on its way to its thread or back.
#[derive(Debug)]
struct Moved(Engine);

// SAFETY: the engine is used by one thread at a time. It shares its memory with
// the ring's thread, by the rules of the queues.
unsafe impl Send for Moved {}

// SAFETY: the pointers are only handed out, and only on the ring's thread.
unsafe impl Send for Areas {}

impl Apart {
  pub(crate) fn new() -> Self {
    Self(Arc::new(Rest {
      stop: AtomicBool::new(false),
      held: Mutex::new(Held::default()),
    }))
  }

  /// One of the shared words, for the calls that wait.
  fn word(&self, at: u32) -> Word {
    let held = self.0.held.lock().unwrap();
    let areas = held.areas.expect("a ring");
    // SAFETY: the offset lies inside the area.
    let word = unsafe { areas.queues.add(at as usize) };
    // SAFETY: the word is aligned, and everybody accesses it as an atomic.
    unsafe { Word::new(word.cast()) }
  }
}

fn area(block: &Option<Block>) -> (NonNull<u8>, usize) {
  let block = block.as_ref().expect("a new engine has its memory");
  (block.at, block.layout.size())
}

impl Kernel for Apart {
  type Fd = ();

  fn number(&self, _fd: &()) -> RawFd {
    unreachable!("no entry names a file here")
  }

  fn setup(&self, entries: u32, params: &mut io_uring_params) -> Result<(), Errno> {
    let engine = Engine::new(Release::V6_18, entries, params)?;
    assert!(params.flags.contains(IoringSetupFlags::NO_SQARRAY));
    params.features =
      IoringFeatureFlags::SINGLE_MMAP | IoringFeatureFlags::NODROP | IoringFeatureFlags::EXT_ARG;
    let (queues, queues_len) = area(&engine.queues);
    let (entries, entries_len) = area(&engine.entries);
    let moved = Moved(engine);
    let rest = Arc::clone(&self.0);
    let mut held = self.0.held.lock().unwrap();
    held.areas = Some(Areas {
      queues,
      queues_len,
      entries,
      entries_len,
    });
    held.thread = Some(thread::spawn(move || {
      let mut moved = moved;
      let mut files = Files::default();
      while !rest.stop.load(Ordering::Relaxed) {
        moved.0.submit(&mut files, u32::MAX);
        thread::yield_now();
      }
      moved
    }));
    Ok(())
  }

  fn map(&self, _ring: &(), area: Area, len: usize) -> Result<NonNull<u8>, Errno> {
    let areas = self.0.held.lock().unwrap().areas.expect("a ring");
    let (at, size) = match area {
      Area::Queues => (areas.queues, areas.queues_len),
      Area::Entries => (areas.entries, areas.entries_len),
    };
    assert!(len <= size, "a mapping longer than its area");
    Ok(at)
  }

  unsafe fn unmap(&self, at: NonNull<u8>, _len: usize) {
    self.0.stop.store(true, Ordering::Relaxed);
    let mut held = self.0.held.lock().unwrap();
    if let Some(thread) = held.thread.take() {
      held.engine = Some(thread.join().expect("the kernel's thread ends"));
    }
    let engine = &mut held.engine.as_mut().expect("the thread has ended").0;
    for block in [&mut engine.queues, &mut engine.entries] {
      if block.as_ref().is_some_and(|block| block.at == at) {
        *block = None;
      }
    }
  }

  unsafe fn register(
    &self,
    _ring: &(),
    op: IoringRegisterOp,
    arg: *mut c_void,
    count: u32,
  ) -> Result<u32, Errno> {
    if op == IoringRegisterOp::RegisterProbe {
      for operation in OPERATIONS {
        // SAFETY: the caller's.
        unsafe { report(operation, arg, count) };
      }
    }
    Ok(0)
  }

  unsafe fn enter(
    &self,
    _ring: &(),
    submit: u32,
    at_least: u32,
    flags: IoringEnterFlags,
    _within: Option<Duration>,
  ) -> Result<u32, Errno> {
    // Both loops look at the other thread's indexes without acquiring anything,
    // so the ring's own loads have to.
    let tail = self.word(offset::SQ_TAIL).load(Ordering::Relaxed);
    let head = self.word(offset::SQ_HEAD);
    while head.load(Ordering::Relaxed) != tail {
      thread::yield_now();
    }
    if flags.contains(IoringEnterFlags::GETEVENTS) {
      let read = self.word(offset::CQ_HEAD).load(Ordering::Relaxed);
      let posted = self.word(offset::CQ_TAIL);
      while posted.load(Ordering::Relaxed).wrapping_sub(read) < at_least {
        thread::yield_now();
      }
    }
    Ok(submit)
  }

  fn affinity(&self) -> Result<CpuSet, Errno> {
    Ok(near())
  }

  fn descriptor_limit(&self) -> Option<u64> {
    None
  }

  fn counter(&self) -> Result<(), Errno> {
    unreachable!("nobody waits here")
  }

  fn take(&self, _counter: &()) -> Result<u64, Errno> {
    unreachable!("nobody waits here")
  }

  fn now(&self) -> u64 {
    unreachable!("nobody waits here")
  }

  fn page_size(&self) -> usize {
    unreachable!("no buffer is lent here")
  }

  fn is_tcp(&self, _fd: &()) -> bool {
    unreachable!("no socket is here")
  }

  fn shutdown(&self, _fd: &(), _how: Shutdown) -> Result<(), Errno> {
    unreachable!("no socket is here")
  }

  unsafe fn own(&self, _number: RawFd) {
    unreachable!("no descriptor is made here")
  }
}
