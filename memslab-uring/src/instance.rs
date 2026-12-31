//! One io_uring instance: its descriptor, its queues in shared memory, and the
//! checks that this kernel has what the ring needs.
//!
//! # The capsule
//!
//! The setup turns the offsets that the kernel gives into pointers, after it
//! has tested each one against the mapping. It also makes the registrations.

use core::{
  ffi::c_void,
  mem::{align_of, size_of},
  ptr::{self, NonNull},
  sync::atomic::AtomicU32,
  time::Duration,
};

use rustix::{
  io::Errno,
  io_uring::{
    IoringEnterFlags, IoringFeatureFlags, IoringOp, IoringRegisterOp, IoringSetupFlags,
    io_uring_buf_reg, io_uring_params, io_uring_sqe,
  },
  thread::CpuSet,
};

use crate::{
  error::{Need, SetupError, Step, SystemRefused},
  kernel::{Area, Kernel},
  queue::{Completion, CompletionParts, Completions, SubmissionParts, Submissions, Word},
};

/// What every instance is created with.
///
/// The kernel runs the ring's work cooperatively at syscall boundaries without
/// cross-CPU interrupts (`COOP_TASKRUN`, with `SINGLE_ISSUER`), and says when
/// there is some (`TASKRUN_FLAG`). An entry that it refuses does not hold up
/// the ones behind it (`SUBMIT_ALL`).
const FLAGS: IoringSetupFlags = IoringSetupFlags::SINGLE_ISSUER
  .union(IoringSetupFlags::COOP_TASKRUN)
  .union(IoringSetupFlags::TASKRUN_FLAG)
  .union(IoringSetupFlags::SUBMIT_ALL)
  .union(IoringSetupFlags::CQSIZE);

/// The features that the ring relies on, each with its name in an error.
const FEATURES: [(IoringFeatureFlags, Need); 3] = [
  (IoringFeatureFlags::SINGLE_MMAP, Need::OneMapping),
  (IoringFeatureFlags::NODROP, Need::KeptCompletions),
  (IoringFeatureFlags::EXT_ARG, Need::TimedWait),
];

/// The operations that the ring relies on, each with its name in an error.
const OPERATIONS: [(IoringOp, Need); 6] = [
  (IoringOp::PollAdd, Need::Poll),
  (IoringOp::AsyncCancel, Need::Cancel),
  (IoringOp::Recv, Need::Receive),
  (IoringOp::Accept, Need::Accept),
  (IoringOp::Send, Need::Send),
  (IoringOp::Connect, Need::Connect),
];

/// How many entries the queues have. The kernel rounds each one up to a power of
/// two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sizes {
  pub(crate) submissions: u32,
  pub(crate) completions: u32,
}

/// One area of shared memory. It is unmapped when this is dropped.
#[derive(Debug)]
struct Mapping<K: Kernel> {
  kernel: K,
  at: NonNull<u8>,
  len: usize,
}

impl<K: Kernel> Mapping<K> {
  /// Maps the first `len` bytes of `area`.
  #[inline]
  fn new(kernel: &K, ring: &K::Fd, area: Area, len: usize) -> Result<Self, SetupError> {
    let at = kernel
      .map(ring, area, len)
      .map_err(|errno| SetupError::System(SystemRefused::new(Step::Map, errno)))?;
    Ok(Self {
      kernel: kernel.clone(),
      at,
      len,
    })
  }

  /// The first of `count` values of type `T` that lie `offset` bytes into the
  /// area, if all of them lie inside it and are aligned.
  #[inline]
  fn at<T>(&self, offset: u32, count: u32) -> Result<NonNull<T>, SetupError> {
    let offset = offset as usize;
    let end = (count as usize)
      .checked_mul(size_of::<T>())
      .and_then(|bytes| offset.checked_add(bytes))
      .ok_or(SetupError::Layout)?;
    if end > self.len {
      return Err(SetupError::Layout);
    }
    // SAFETY: `offset <= end <= len`, so the pointer stays inside the mapping
    // or at its end.
    let first = unsafe { self.at.add(offset) }.cast::<T>();
    if first.is_aligned() {
      Ok(first)
    } else {
      Err(SetupError::Layout)
    }
  }

  /// The shared word that lies `offset` bytes into the area.
  #[inline]
  fn word(&self, offset: u32) -> Result<Word, SetupError> {
    let at = self.at::<AtomicU32>(offset, 1)?;
    // SAFETY: the word lies inside the mapping, aligned. The kernel accesses it
    // whole. On this side only `Word` does, and the instance keeps every one of
    // them beside this mapping.
    Ok(unsafe { Word::new(at) })
  }
}

impl<K: Kernel> Drop for Mapping<K> {
  #[inline]
  fn drop(&mut self) {
    // SAFETY: the address and the length are those of this mapping, which only
    // this drop unmaps. Whatever pointed into it was dropped before, or is
    // dropped with it and never used again.
    unsafe { self.kernel.unmap(self.at, self.len) };
  }
}

/// An instance: the queues, their memory and the descriptor.
///
/// The fields are dropped in this order. The queues hold pointers into the
/// mappings. The mappings keep the kernel's side alive just as the descriptor
/// does, so the instance ends when the last of the three has gone.
#[derive(Debug)]
pub(crate) struct Instance<K: Kernel> {
  submissions: Submissions,
  completions: Completions,
  _queues: Mapping<K>,
  _entries: Mapping<K>,
  ring: K::Fd,
  kernel: K,
}

impl<K: Kernel> Instance<K> {
  /// A new instance on `kernel`, which belongs to the calling thread.
  pub(crate) fn new(kernel: K, sizes: Sizes) -> Result<Self, SetupError> {
    let (ring, params) = create(&kernel, sizes)?;
    for (feature, need) in FEATURES {
      if !params.features.contains(feature) {
        return Err(SetupError::Missing(need));
      }
    }
    let own_array = !params.flags.contains(IoringSetupFlags::NO_SQARRAY);

    let queues = Mapping::new(
      &kernel,
      &ring,
      Area::Queues,
      queues_len(&params, own_array)?,
    )?;
    let bytes = (params.sq_entries as usize)
      .checked_mul(size_of::<io_uring_sqe>())
      .ok_or(SetupError::Layout)?;
    let entries = Mapping::new(&kernel, &ring, Area::Entries, bytes)?;

    let powers = params.sq_entries.is_power_of_two() && params.cq_entries.is_power_of_two();
    if !powers {
      return Err(SetupError::Layout);
    }
    if own_array {
      let array = queues.at::<u32>(params.sq_off.array, params.sq_entries)?;
      number_places(array, params.sq_entries);
    }
    let submissions = SubmissionParts {
      head: queues.word(params.sq_off.head)?,
      tail: queues.word(params.sq_off.tail)?,
      flags: queues.word(params.sq_off.flags)?,
      entries: entries.at(0, params.sq_entries)?,
      len: params.sq_entries,
    };
    let completions = CompletionParts {
      head: queues.word(params.cq_off.head)?,
      tail: queues.word(params.cq_off.tail)?,
      overflow: queues.word(params.cq_off.overflow)?,
      entries: queues.at::<Completion>(params.cq_off.cqes, params.cq_entries)?,
      len: params.cq_entries,
    };
    let instance = Self {
      // SAFETY: the length is a power of two, and `at` found that many entries
      // inside the mapping, which is dropped after the queue.
      submissions: unsafe { Submissions::new(submissions) },
      // SAFETY: as above.
      completions: unsafe { Completions::new(completions) },
      _queues: queues,
      _entries: entries,
      ring,
      kernel,
    };
    instance.check_operations()?;
    instance.hold_workers()?;
    Ok(instance)
  }

  /// The queue that the ring fills.
  #[inline]
  pub(crate) fn submissions(&mut self) -> &mut Submissions {
    &mut self.submissions
  }

  /// The queue that the ring empties.
  #[inline]
  pub(crate) fn completions(&mut self) -> &mut Completions {
    &mut self.completions
  }

  /// Lets the kernel see every entry written so far, gives it back every place
  /// read so far, and enters it as [`Kernel::enter`] does. Returns how many
  /// entries the kernel took.
  ///
  /// # Safety
  ///
  /// That of [`Kernel::enter`], for every entry that was pushed.
  #[inline]
  pub(crate) unsafe fn enter(
    &mut self,
    submit: u32,
    at_least: u32,
    flags: IoringEnterFlags,
    within: Option<Duration>,
  ) -> Result<u32, Errno> {
    self.completions.publish();
    self.submissions.publish();
    // SAFETY: the caller's.
    unsafe {
      self
        .kernel
        .enter(&self.ring, submit, at_least, flags, within)
    }
  }

  /// Tells the kernel where a group of receive buffers will be lent.
  ///
  /// # Safety
  ///
  /// The memory that `buffers` describes stays there, and holds entries as the
  /// kernel wants them, for as long as an operation in flight can take one.
  pub(crate) unsafe fn register_buffers(
    &self,
    mut buffers: io_uring_buf_reg,
  ) -> Result<(), SetupError> {
    // SAFETY: the call reads what `buffers` holds, and keeps the memory that it
    // describes, which is there by the caller's word.
    unsafe {
      self.kernel.register(
        &self.ring,
        IoringRegisterOp::RegisterPbufRing,
        ptr::from_mut(&mut buffers).cast::<c_void>(),
        1,
      )
    }
    .map_err(|errno| SetupError::System(SystemRefused::new(Step::RegisterBuffers, errno)))?;
    Ok(())
  }

  /// Checks that the kernel has every operation that the ring uses.
  fn check_operations(&self) -> Result<(), SetupError> {
    let mut probe = Probe::default();
    let count = probe.operations.len() as u32;
    // SAFETY: the call reads and writes a header and `count` operations behind
    // it, which is what `probe` is, and keeps nothing.
    unsafe {
      self.kernel.register(
        &self.ring,
        IoringRegisterOp::RegisterProbe,
        ptr::from_mut(&mut probe).cast::<c_void>(),
        count,
      )
    }
    .map_err(|errno| SetupError::System(SystemRefused::new(Step::Probe, errno)))?;
    for (operation, need) in OPERATIONS {
      if !probe.has(operation) {
        return Err(SetupError::Missing(need));
      }
    }
    Ok(())
  }

  /// Keeps the kernel's worker threads few and near.
  ///
  /// No operation of the ring needs one. If one is started all the same, there
  /// is at most one of each of the two kinds, and it stays on the processors
  /// that this thread may use. Otherwise it could run on another ring's. That
  /// would only cost time, so a ring does without the pin where the system
  /// refuses it. Linux does so on a machine that can have more than 1,024
  /// processors: the set that it is asked to fill has no place for them.
  fn hold_workers(&self) -> Result<(), SetupError> {
    let mut limits = [1_u32; 2];
    // SAFETY: the call reads and writes these two numbers, and keeps nothing.
    unsafe {
      self.kernel.register(
        &self.ring,
        IoringRegisterOp::RegisterIowqMaxWorkers,
        ptr::from_mut(&mut limits).cast::<c_void>(),
        2,
      )
    }
    .map_err(|errno| SetupError::System(SystemRefused::new(Step::LimitWorkers, errno)))?;

    if let Ok(mut mask) = self.kernel.affinity() {
      // SAFETY: the call reads as many bytes as the mask has, and keeps nothing.
      let _ = unsafe {
        self.kernel.register(
          &self.ring,
          IoringRegisterOp::RegisterIowqAff,
          ptr::from_mut(&mut mask).cast::<c_void>(),
          size_of::<CpuSet>() as u32,
        )
      };
    }
    Ok(())
  }
}

/// Creates an instance, with the newest layout that the kernel knows.
fn create<K: Kernel>(kernel: &K, sizes: Sizes) -> Result<(K::Fd, io_uring_params), SetupError> {
  // The array between the indexes and the entries went in Linux 6.6.
  for flags in [FLAGS.union(IoringSetupFlags::NO_SQARRAY), FLAGS] {
    let mut params = io_uring_params::default();
    params.flags = flags;
    params.cq_entries = sizes.completions;
    match kernel.setup(sizes.submissions, &mut params) {
      Ok(ring) => return Ok((ring, params)),
      // A flag that the kernel does not know.
      Err(Errno::INVAL) => {}
      Err(Errno::NOSYS) => return Err(SetupError::Unsupported),
      Err(Errno::PERM | Errno::ACCESS) => return Err(SetupError::Forbidden),
      Err(errno) => return Err(SetupError::System(SystemRefused::new(Step::Create, errno))),
    }
  }
  Err(SetupError::TooOld)
}

/// The length of the area with both queues: up to the end of the completion
/// entries, or of the array of places, whichever lies further back.
#[inline]
fn queues_len(params: &io_uring_params, own_array: bool) -> Result<usize, SetupError> {
  let end = |offset: u32, count: u32, size: usize| {
    (count as usize)
      .checked_mul(size)
      .and_then(|bytes| bytes.checked_add(offset as usize))
      .ok_or(SetupError::Layout)
  };
  let completions = end(
    params.cq_off.cqes,
    params.cq_entries,
    size_of::<Completion>(),
  )?;
  if !own_array {
    return Ok(completions);
  }
  let array = end(params.sq_off.array, params.sq_entries, size_of::<u32>())?;
  Ok(completions.max(array))
}

/// Makes the array say that place `n` of the queue holds entry `n`, once and for
/// all: the ring has no use for another order.
#[inline]
fn number_places(array: NonNull<u32>, len: u32) {
  for index in 0..len {
    // SAFETY: the caller's array has `len` places.
    let place = unsafe { array.add(index as usize) };
    // SAFETY: the place lies inside the array. The kernel reads it only while
    // it takes entries, and none was submitted yet.
    unsafe { place.write(index) };
  }
}

/// What `IORING_REGISTER_PROBE` fills in: a header, and one record for each
/// operation, by its number.
///
/// The kernel may know operations that this crate does not, so their numbers
/// are plain integers here.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct Probe {
  header: [u32; 4],
  operations: [ProbedOperation; 256],
}

/// One operation of a [`Probe`].
#[derive(Clone, Copy, Debug, Default)]
#[repr(C)]
struct ProbedOperation {
  number: u8,
  reserved: u8,
  flags: u16,
  reserved_too: u32,
}

/// The flag of an operation that the kernel has.
const SUPPORTED: u16 = 1;

const _: () = {
  assert!(size_of::<Probe>() == 16 + 256 * 8);
  assert!(align_of::<Probe>() == 4);
};

impl Default for Probe {
  #[inline]
  fn default() -> Self {
    Self {
      header: [0; 4],
      operations: [ProbedOperation::default(); 256],
    }
  }
}

impl Probe {
  /// Whether the kernel has `operation`.
  #[inline]
  fn has(&self, operation: IoringOp) -> bool {
    self
      .operations
      .get(operation as usize)
      .is_some_and(|found| found.flags & SUPPORTED != 0)
  }
}

#[cfg(test)]
mod tests;
