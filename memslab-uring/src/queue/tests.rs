//! The queues over memory that the test owns, with the test as the kernel.

use core::cell::UnsafeCell;

use rustix::io_uring::io_uring_user_data;

use super::*;

/// The memory of both queues, with `N` entries each.
struct Memory<const N: usize> {
  words: [AtomicU32; 6],
  submissions: UnsafeCell<[io_uring_sqe; N]>,
  completions: UnsafeCell<[Completion; N]>,
}

const SQ_HEAD: usize = 0;
const SQ_TAIL: usize = 1;
const SQ_FLAGS: usize = 2;
const CQ_HEAD: usize = 3;
const CQ_TAIL: usize = 4;
const CQ_OVERFLOW: usize = 5;

impl<const N: usize> Memory<N> {
  /// Zeroed memory whose indexes all start at `start`.
  fn new(start: u32) -> Box<Self> {
    let words = [start, start, 0, start, start, 0].map(AtomicU32::new);
    Box::new(Self {
      words,
      submissions: UnsafeCell::new([io_uring_sqe::default(); N]),
      completions: UnsafeCell::new([Completion::new(0, 0, IoringCqeFlags::empty()); N]),
    })
  }

  fn word(&self, index: usize) -> Word {
    // SAFETY: the word is an atomic, and the test keeps the memory longer than
    // the queues.
    unsafe { Word::new(NonNull::from(&self.words[index])) }
  }

  fn submissions(&self) -> Submissions {
    let parts = SubmissionParts {
      head: self.word(SQ_HEAD),
      tail: self.word(SQ_TAIL),
      flags: self.word(SQ_FLAGS),
      entries: NonNull::new(self.submissions.get().cast()).unwrap(),
      len: N as u32,
    };
    // SAFETY: `N` is a power of two in every test, and so many entries are there.
    unsafe { Submissions::new(parts) }
  }

  fn completions(&self) -> Completions {
    let parts = CompletionParts {
      head: self.word(CQ_HEAD),
      tail: self.word(CQ_TAIL),
      overflow: self.word(CQ_OVERFLOW),
      entries: NonNull::new(self.completions.get().cast()).unwrap(),
      len: N as u32,
    };
    // SAFETY: as in `submissions`.
    unsafe { Completions::new(parts) }
  }

  fn load(&self, index: usize) -> u32 {
    self.words[index].load(Ordering::Acquire)
  }

  /// Takes one entry, as the kernel does. Returns its number.
  fn take(&self) -> Option<u64> {
    let head = self.load(SQ_HEAD);
    if head == self.load(SQ_TAIL) {
      return None;
    }
    let first = self.submissions.get().cast::<io_uring_sqe>();
    // SAFETY: the index is below `N`.
    let place = unsafe { first.add(head as usize % N) };
    // SAFETY: the entry lies before the tail, so the ring has written it, and
    // does not touch it before the head has moved.
    let entry = unsafe { place.read() };
    self.words[SQ_HEAD].store(head.wrapping_add(1), Ordering::Release);
    Some(entry.user_data.u64_())
  }

  /// Posts a completion, as the kernel does. Whether there was room.
  fn post(&self, number: u64) -> bool {
    let tail = self.load(CQ_TAIL);
    if tail.wrapping_sub(self.load(CQ_HEAD)) == N as u32 {
      return false;
    }
    let first = self.completions.get().cast::<Completion>();
    // SAFETY: the index is below `N`.
    let place = unsafe { first.add(tail as usize % N) };
    // SAFETY: there was room, so the ring has read what was there.
    unsafe { place.write(Completion::new(number, -7, IoringCqeFlags::MORE)) };
    self.words[CQ_TAIL].store(tail.wrapping_add(1), Ordering::Release);
    true
  }
}

fn numbered(number: u64) -> io_uring_sqe {
  io_uring_sqe {
    user_data: io_uring_user_data::from_u64(number),
    ..io_uring_sqe::default()
  }
}

/// Where the indexes start: at zero, as the real kernel has them, and so that
/// they wrap in the middle of the test.
const STARTS: [u32; 3] = [0, u32::MAX, u32::MAX - 5];

#[test]
fn entries_come_out_in_order_over_many_laps() {
  for start in STARTS {
    let memory = Memory::<4>::new(start);
    let mut queue = memory.submissions();
    let (mut pushed, mut taken) = (0, 0);
    for round in 0..20 {
      while queue.push(numbered(pushed)) {
        pushed += 1;
      }
      assert_eq!((queue.waiting(), queue.room()), (4, 0));
      queue.publish();
      for _ in 0..=round % 4 {
        assert_eq!(memory.take(), Some(taken));
        taken += 1;
      }
      assert_eq!(u64::from(queue.waiting()), pushed - taken);
    }
  }
}

#[test]
fn an_entry_is_hidden_until_it_is_published() {
  let memory = Memory::<8>::new(u32::MAX);
  let mut queue = memory.submissions();
  assert!(queue.push(numbered(1)));
  assert!(queue.push(numbered(2)));
  assert_eq!((queue.waiting(), queue.room()), (2, 6));
  assert_eq!(memory.take(), None);
  queue.publish();
  assert!(queue.push(numbered(3)));
  assert_eq!((memory.take(), memory.take()), (Some(1), Some(2)));
  assert_eq!(memory.take(), None);
  queue.publish();
  assert_eq!(memory.take(), Some(3));
}

#[test]
fn a_queue_starts_where_the_kernel_stands() {
  let memory = Memory::<2>::new(41);
  assert_eq!(memory.submissions().waiting(), 0);
  assert_eq!(memory.completions().waiting(), 0);
}

#[test]
fn the_flags_are_the_kernels() {
  let memory = Memory::<2>::new(0);
  let queue = memory.submissions();
  assert_eq!(queue.flags(), IoringSqFlags::empty());
  // A flag that nobody knows yet is kept.
  let flags = (1 << 2) | (1 << 30);
  memory.words[SQ_FLAGS].store(flags, Ordering::Relaxed);
  assert!(queue.flags().contains(IoringSqFlags::TASKRUN));
  assert_eq!(queue.flags().bits(), flags);
}

#[test]
fn completions_come_out_in_order_and_give_their_places_back() {
  for start in STARTS {
    let memory = Memory::<4>::new(start);
    let mut queue = memory.completions();
    let (mut posted, mut read) = (0, 0);
    for round in 0..20 {
      while memory.post(posted) {
        posted += 1;
      }
      assert_eq!(u64::from(queue.waiting()), posted - read);
      for _ in 0..=round % 4 {
        let completion = queue.pop().unwrap();
        assert_eq!(completion.user_data(), read);
        assert_eq!(completion.result(), -7);
        assert_eq!(completion.flags(), IoringCqeFlags::MORE);
        read += 1;
      }
      // The kernel does not get the places back before it is told.
      assert!(!memory.post(posted));
      queue.publish();
    }
    while queue.pop().is_some() {
      read += 1;
    }
    assert_eq!(read, posted);
    assert_eq!(queue.waiting(), 0);
  }
}

/// The same with both of rustix's ways to the kernel.
#[test]
fn a_number_below_every_error_is_an_input_output_error() {
  let outcome = |result| Completion::new(0, result, IoringCqeFlags::empty()).outcome();
  assert_eq!(outcome(0), Ok(0));
  assert_eq!(outcome(i32::MAX), Ok(0x7FFF_FFFF));
  assert_eq!(outcome(-1), Err(Errno::PERM));
  assert_eq!(outcome(-4095), Err(Errno::from_raw_os_error(4095)));
  assert_eq!(outcome(-4096), Err(Errno::IO));
  assert_eq!(outcome(i32::MIN), Err(Errno::IO));
}

#[test]
fn a_lost_completion_is_counted() {
  let memory = Memory::<2>::new(0);
  let queue = memory.completions();
  assert_eq!(queue.lost(), 0);
  memory.words[CQ_OVERFLOW].store(3, Ordering::Relaxed);
  assert_eq!(queue.lost(), 3);
}
