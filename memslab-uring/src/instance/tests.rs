use super::*;
use crate::{
  entry,
  kernel::{
    linux::Linux,
    sim::{Call, Release, Sim, apart::Apart},
  },
};

const SIZES: Sizes = Sizes {
  submissions: 8,
  completions: 16,
};

/// Submits `entries` over many laps, and reads as many completions.
fn drive<K: Kernel>(ring: &mut Instance<K>, entries: u64) {
  let (mut pushed, mut read) = (0, 0);
  while read < entries {
    while pushed < entries && ring.submissions().push(entry::nop(pushed)) {
      pushed += 1;
    }
    let waiting = (pushed - read) as u32;
    // SAFETY: the entries name no memory.
    let taken = unsafe { ring.enter(waiting, waiting, IoringEnterFlags::GETEVENTS, None) };
    assert_eq!(taken, Ok(waiting));
    while let Some(completion) = ring.completions().pop() {
      assert_eq!((completion.user_data(), completion.result()), (read, 0));
      read += 1;
    }
  }
}

#[test]
fn every_release_runs() {
  for release in Release::ALL {
    let kernel = Sim::new(release);
    let mut ring = Instance::new(kernel.clone(), SIZES).unwrap();
    drive(&mut ring, 100);
    drop(ring);
    assert_eq!((kernel.open(), kernel.has_instance()), (0, false));
  }
}

/// The only test that shows whether each index is published with a release and
/// read with an acquire: nothing else orders the two threads. A race detector
/// has to watch it.
#[test]
fn a_kernel_on_another_thread_sees_whole_entries() {
  let mut ring = Instance::new(Apart::new(), SIZES).unwrap();
  drive(&mut ring, if cfg!(miri) { 60 } else { 10_000 });
}

#[test]
#[cfg_attr(any(miri, memslab_msan), ignore = "it needs a real kernel")]
fn the_real_kernel_runs() {
  let mut ring = Instance::new(Linux, SIZES).unwrap();
  drive(&mut ring, 10_000);
}

#[test]
#[cfg_attr(any(miri, memslab_msan), ignore = "it needs a real kernel")]
fn the_real_kernel_takes_the_largest_queues() {
  let sizes = Sizes {
    submissions: 32_768,
    completions: 65_536,
  };
  let mut ring = Instance::new(Linux, sizes).unwrap();
  drive(&mut ring, 40_000);
}

#[test]
fn a_size_is_rounded_up() {
  let kernel = Sim::new(Release::V6_18);
  let sizes = Sizes {
    submissions: 5,
    completions: 17,
  };
  let mut ring = Instance::new(kernel, sizes).unwrap();
  assert_eq!(ring.submissions().room(), 8);
  drive(&mut ring, 50);
}

fn refusal(kernel: &Sim) -> SetupError {
  let refused = Instance::new(kernel.clone(), SIZES).unwrap_err();
  assert_eq!(
    (kernel.open(), kernel.has_instance()),
    (0, false),
    "{refused}"
  );
  refused
}

#[test]
fn a_kernel_that_has_no_io_uring_says_so() {
  for (errno, expected) in [
    (Errno::NOSYS, SetupError::Unsupported),
    (Errno::PERM, SetupError::Forbidden),
    (Errno::ACCESS, SetupError::Forbidden),
    (
      Errno::NOMEM,
      SetupError::System(SystemRefused::new(Step::Create, Errno::NOMEM)),
    ),
  ] {
    let kernel = Sim::new(Release::V6_18);
    kernel.refuse(Call::Setup, 1, errno);
    assert_eq!(refusal(&kernel), expected);
    assert_eq!(kernel.calls(Call::Setup), 1);
  }
}

#[test]
fn a_kernel_that_does_not_know_the_flags_is_too_old() {
  let kernel = Sim::new(Release::V6_1);
  kernel.refuse(Call::Setup, 2, Errno::INVAL);
  assert_eq!(refusal(&kernel), SetupError::TooOld);
  assert_eq!(kernel.calls(Call::Setup), 2);
}

/// Whichever step fails, what the steps before it took is given back.
#[test]
fn every_step_can_be_refused() {
  let steps = [
    (Call::Map, 1, Step::Map),
    (Call::Map, 2, Step::Map),
    (Call::Register, 1, Step::Probe),
    (Call::Register, 2, Step::LimitWorkers),
  ];
  for release in Release::ALL {
    for (call, nth, step) in steps {
      let kernel = Sim::new(release);
      kernel.refuse(call, nth, Errno::NOMEM);
      let expected = SetupError::System(SystemRefused::new(step, Errno::NOMEM));
      assert_eq!(refusal(&kernel), expected);
      assert_eq!(kernel.calls(call), nth);
    }
  }
}

/// No operation needs a worker, so nothing depends on where one would run.
#[test]
fn a_ring_does_without_the_pin_of_its_workers() {
  for (call, nth, registrations) in [(Call::Affinity, 1, 2), (Call::Register, 3, 3)] {
    let kernel = Sim::new(Release::V6_18);
    kernel.refuse(call, nth, Errno::INVAL);
    let mut ring = Instance::new(kernel.clone(), SIZES).unwrap();
    assert_eq!(kernel.calls(call), nth);
    assert_eq!(kernel.calls(Call::Register), registrations);
    drive(&mut ring, 20);
  }
}

#[test]
fn a_missing_feature_has_a_name() {
  for (feature, need) in FEATURES {
    let kernel = Sim::new(Release::V6_18);
    kernel.lack(feature);
    assert_eq!(refusal(&kernel), SetupError::Missing(need));
  }
  for (operation, need) in OPERATIONS {
    let kernel = Sim::new(Release::V6_18);
    kernel.go_without(operation);
    assert_eq!(refusal(&kernel), SetupError::Missing(need));
  }
}

/// The setup trusts no offset: each one is tested against the mapping, and for
/// its alignment, before it becomes a pointer.
#[test]
fn an_offset_outside_the_queues_is_refused() {
  const FAR: u32 = 1 << 30;
  let twists: [fn(&mut io_uring_params); 16] = [
    |params| params.sq_off.head = FAR,
    |params| params.sq_off.tail = FAR,
    |params| params.sq_off.flags = FAR,
    |params| params.cq_off.head = FAR,
    |params| params.cq_off.tail = FAR,
    |params| params.cq_off.overflow = FAR,
    |params| params.sq_off.head = u32::MAX,
    |params| params.sq_off.tail += 2,
    |params| params.sq_off.flags += 1,
    |params| params.cq_off.head += 3,
    |params| params.cq_off.tail += 2,
    |params| params.cq_off.overflow += 1,
    |params| params.cq_off.cqes -= 4,
    |params| params.sq_entries = 7,
    |params| params.cq_entries = 15,
    |params| params.sq_entries = 0,
  ];
  for twist in twists {
    let kernel = Sim::new(Release::V6_18);
    kernel.twist(twist);
    assert_eq!(refusal(&kernel), SetupError::Layout);
  }
  // The array of places, where there is one.
  let kernel = Sim::new(Release::V6_1);
  kernel.twist(|params| params.sq_off.array += 1);
  assert_eq!(refusal(&kernel), SetupError::Layout);
}

/// A mapping that would be longer than what the kernel offers.
#[test]
fn a_length_that_the_kernel_does_not_have_is_refused() {
  for twist in [
    (|params| params.cq_off.cqes = 1 << 30) as fn(&mut io_uring_params),
    |params| params.cq_entries = 1 << 20,
    |params| params.sq_entries = 1 << 20,
  ] {
    let kernel = Sim::new(Release::V6_18);
    kernel.twist(twist);
    let expected = SetupError::System(SystemRefused::new(Step::Map, Errno::INVAL));
    assert_eq!(refusal(&kernel), expected);
  }
}
