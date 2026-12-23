//! The two queues, as the ring's side of the memory that it shares with the
//! kernel.
//!
//! Each queue is an array of entries and two indexes that only grow, and wrap.
//! The side that fills a queue moves its tail, and the side that empties it its
//! head:
//!
//! | | the ring | the kernel |
//! |---|---|---|
//! | submission | writes entries, then stores the tail | loads the tail, reads entries, then stores the head |
//! | completion | loads the tail, reads entries, then stores the head | writes entries, then stores the tail |
//!
//! Every one of those stores is a release and every one of those loads an
//! acquire, so an entry is whole before the other side can see it, and read
//! before the other side can write over it.
//!
//! # The capsule
//!
//! This module reaches the shared memory through raw pointers and atomics, and
//! never makes a reference to an entry. Its proofs all rest on what the
//! constructors ask for: the memory is there, whole and aligned, for as long as
//! the queue is used. `Instance` keeps the queues beside their mappings.

use core::{
  mem::{offset_of, size_of},
  ptr::NonNull,
  sync::atomic::{AtomicU32, Ordering},
};

use rustix::{
  io::Errno,
  io_uring::{IORING_CQE_BUFFER_SHIFT, IoringCqeFlags, IoringSqFlags, io_uring_cqe, io_uring_sqe},
};

/// How the ring publishes the entries that it has written.
///
/// The tail is what makes them visible, so nothing else orders their bytes
/// before it: the kernel may look at the queue from another processor.
pub(crate) const PUBLISH: Ordering = if cfg!(memslab_uring_canary_tail) {
  Ordering::Relaxed
} else {
  Ordering::Release
};

/// One word that both sides access: an index, a set of flags or a count.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Word(NonNull<AtomicU32>);

impl Word {
  /// The word at `at`.
  ///
  /// # Safety
  ///
  /// For as long as the word is used, `at` can be read and written as an
  /// atomic, and nobody accesses it in another way.
  #[inline]
  pub(crate) const unsafe fn new(at: NonNull<AtomicU32>) -> Self {
    Self(at)
  }

  /// What the word holds.
  #[inline]
  pub(crate) fn load(self, order: Ordering) -> u32 {
    // SAFETY: `new` was promised that the word can be used as an atomic.
    unsafe { self.0.as_ref() }.load(order)
  }

  /// Makes the word hold `value`.
  #[inline]
  pub(crate) fn store(self, value: u32, order: Ordering) {
    // SAFETY: as in `load`.
    unsafe { self.0.as_ref() }.store(value, order);
  }
}

/// The submission queue: the ring fills it.
#[derive(Debug)]
pub(crate) struct Submissions {
  head: Word,
  tail: Word,
  flags: Word,
  entries: NonNull<io_uring_sqe>,
  /// How many entries there are: a power of two.
  len: u32,
  /// The tail that covers every entry written, published or not.
  written: u32,
}

/// Where the parts of the submission queue lie.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SubmissionParts {
  pub(crate) head: Word,
  pub(crate) tail: Word,
  pub(crate) flags: Word,
  pub(crate) entries: NonNull<io_uring_sqe>,
  pub(crate) len: u32,
}

impl Submissions {
  /// The queue made of `parts`.
  ///
  /// # Safety
  ///
  /// `len` is a power of two. For as long as the queue is used, that many
  /// entries lie at `entries`. The kernel only reads them, and only those
  /// between the head and the tail.
  #[inline]
  pub(crate) unsafe fn new(parts: SubmissionParts) -> Self {
    Self {
      head: parts.head,
      tail: parts.tail,
      flags: parts.flags,
      entries: parts.entries,
      len: parts.len,
      // Nobody else stores the tail, so what it holds is what this side wrote.
      written: parts.tail.load(Ordering::Relaxed),
    }
  }

  /// How many entries the kernel has not taken yet, published or not.
  #[inline]
  pub(crate) fn waiting(&self) -> u32 {
    // The acquire makes the kernel's reads of the entries that it took happen
    // before this side writes over them.
    self.written.wrapping_sub(self.head.load(Ordering::Acquire))
  }

  /// How many entries can be written before the kernel takes some.
  #[inline]
  pub(crate) fn room(&self) -> u32 {
    self.len.saturating_sub(self.waiting())
  }

  /// Writes `entry` into the next free place. Whether there was one.
  #[inline]
  pub(crate) fn push(&mut self, entry: io_uring_sqe) -> bool {
    if self.room() == 0 {
      return false;
    }
    let index = self.written & self.len.wrapping_sub(1);
    // SAFETY: `len` is a power of two, so `index` is below it, and the entry
    // lies in the array.
    let place = unsafe { self.entries.add(index as usize) };
    // SAFETY: the place is inside the array. It is neither published nor still
    // to be taken, since there was room, so the kernel does not look at it.
    unsafe { place.write(entry) };
    self.written = self.written.wrapping_add(1);
    true
  }

  /// Lets the kernel see every entry written so far.
  #[inline]
  pub(crate) fn publish(&mut self) {
    self.tail.store(self.written, PUBLISH);
  }

  /// What the kernel wants the ring to know. It is a hint: whoever acts on it
  /// makes a system call, and the call orders everything else.
  #[inline]
  pub(crate) fn flags(&self) -> IoringSqFlags {
    IoringSqFlags::from_bits_retain(self.flags.load(Ordering::Relaxed))
  }
}

/// What the kernel reports about one operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct Completion {
  user_data: u64,
  result: i32,
  flags: u32,
}

// The kernel writes the entries, so their layout is the kernel's.
const _: () = {
  assert!(size_of::<Completion>() == size_of::<io_uring_cqe>());
  assert!(align_of::<Completion>() == align_of::<io_uring_cqe>());
  assert!(offset_of!(Completion, user_data) == offset_of!(io_uring_cqe, user_data));
  assert!(offset_of!(Completion, result) == offset_of!(io_uring_cqe, res));
  assert!(offset_of!(Completion, flags) == offset_of!(io_uring_cqe, flags));
};

impl Completion {
  /// A completion as a kernel writes it.
  #[cfg(any(test, memslab_uring_sim))]
  #[inline]
  pub(crate) const fn new(user_data: u64, result: i32, flags: IoringCqeFlags) -> Self {
    Self {
      user_data,
      result,
      flags: flags.bits(),
    }
  }

  /// The number that the operation's entry carried.
  #[inline]
  pub(crate) const fn user_data(&self) -> u64 {
    self.user_data
  }

  /// The number that the kernel has sent as the operation's result.
  #[cfg(any(test, memslab_uring_sim))]
  pub(crate) const fn result(&self) -> i32 {
    self.result
  }

  /// What came of the operation: what its system call would have returned, or
  /// why it failed.
  ///
  /// The kernel's errors are the numbers from -4095 to -1. It sends none below
  /// them, and one would count as `EIO`. The range is tested here, because
  /// rustix takes any number for an error where it goes through libc.
  #[inline]
  pub(crate) fn outcome(&self) -> Result<u32, Errno> {
    let errno = match self.result {
      result @ 0.. => return Ok(result.unsigned_abs()),
      error @ -4095..0 => Errno::try_from_raw_os_error(error.saturating_neg()),
      _ => None,
    };
    Err(errno.unwrap_or(Errno::IO))
  }

  /// What else there is to know about it.
  #[inline]
  pub(crate) const fn flags(&self) -> IoringCqeFlags {
    IoringCqeFlags::from_bits_retain(self.flags)
  }

  /// Whether the entry is over: no other completion of it comes.
  #[inline]
  pub(crate) const fn is_last(&self) -> bool {
    !self.flags().contains(IoringCqeFlags::MORE)
  }

  /// The number of the receive buffer that the kernel has used, if it has used
  /// one. It lies in the upper half of the flags.
  #[inline]
  pub(crate) const fn buffer(&self) -> Option<u16> {
    if self.flags().contains(IoringCqeFlags::BUFFER) {
      Some((self.flags >> IORING_CQE_BUFFER_SHIFT) as u16)
    } else {
      None
    }
  }
}

/// The completion queue: the ring empties it.
#[derive(Debug)]
pub(crate) struct Completions {
  head: Word,
  tail: Word,
  overflow: Word,
  entries: NonNull<Completion>,
  /// How many entries there are: a power of two.
  len: u32,
  /// The next entry to read. The kernel knows of it once it is published.
  read: u32,
  /// The tail as it was last loaded: every entry before it is whole.
  seen: u32,
}

/// Where the parts of the completion queue lie.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CompletionParts {
  pub(crate) head: Word,
  pub(crate) tail: Word,
  pub(crate) overflow: Word,
  pub(crate) entries: NonNull<Completion>,
  pub(crate) len: u32,
}

impl Completions {
  /// The queue made of `parts`.
  ///
  /// # Safety
  ///
  /// `len` is a power of two. For as long as the queue is used, that many
  /// entries lie at `entries`. The kernel writes them, and only those that are
  /// not between the head and the tail.
  #[inline]
  pub(crate) unsafe fn new(parts: CompletionParts) -> Self {
    // Nobody else stores the head, so what it holds is what this side read.
    let read = parts.head.load(Ordering::Relaxed);
    Self {
      head: parts.head,
      tail: parts.tail,
      overflow: parts.overflow,
      entries: parts.entries,
      len: parts.len,
      read,
      seen: read,
    }
  }

  /// How many completions there are to read.
  #[inline]
  pub(crate) fn waiting(&self) -> u32 {
    self.tail.load(Ordering::Acquire).wrapping_sub(self.read)
  }

  /// Reads the next completion, if there is one.
  #[inline]
  pub(crate) fn pop(&mut self) -> Option<Completion> {
    if self.read == self.seen {
      // The acquire makes the kernel's writes of the entries happen before
      // this side reads them.
      self.seen = self.tail.load(Ordering::Acquire);
      if self.read == self.seen {
        return None;
      }
    }
    let index = self.read & self.len.wrapping_sub(1);
    // SAFETY: `len` is a power of two, so `index` is below it, and the entry
    // lies in the array.
    let place = unsafe { self.entries.add(index as usize) };
    // SAFETY: the place is inside the array, and before a tail that was loaded
    // with acquire, so the kernel has written it. It writes there again only
    // after the head has passed it, which `publish` does later.
    let completion = unsafe { place.read() };
    self.read = self.read.wrapping_add(1);
    Some(completion)
  }

  /// Gives the places of everything read so far back to the kernel.
  #[inline]
  pub(crate) fn publish(&mut self) {
    // The release makes this side's reads of the entries happen before the
    // kernel writes over them.
    self.head.store(self.read, Ordering::Release);
  }

  /// The completions that wait to be read.
  #[cfg(any(test, memslab_uring_sim))]
  pub(crate) fn unread(&self) -> Vec<Completion> {
    let index = |place: u32| (place & self.len.wrapping_sub(1)) as usize;
    (0..self.waiting())
      .map(|behind| {
        // SAFETY: the index is below `len`.
        let place = unsafe { self.entries.add(index(self.read.wrapping_add(behind))) };
        // SAFETY: as in `pop`: the entry lies before a tail that was loaded with
        // acquire, and behind the head.
        unsafe { place.read() }
      })
      .collect()
  }

  /// How many completions the kernel has thrown away: it could neither post
  /// nor keep them. From then on nobody knows what is still in flight.
  #[inline]
  pub(crate) fn lost(&self) -> u32 {
    self.overflow.load(Ordering::Relaxed)
  }
}

#[cfg(test)]
mod tests;
