//! The allocation oracle for [`ScratchSlab`]: construction counts, zero
//! allocations after `new`, `AllocFailed` reporting, and drop-time wipe.
#![cfg(any(feature = "std", feature = "alloc"))]

#[path = "support/counting.rs"]
mod counting;

use counting::{Counting, Counts, measure};
use memslab::ScratchSlab;

#[global_allocator]
static A: Counting = Counting;

const SECRET: &[u8; 12] = b"SECRETSECRET";

#[test]
fn new_allocates_once() {
  let (slab, counts) = measure(|| ScratchSlab::new(64).unwrap());
  assert_eq!(
    counts,
    Counts {
      allocs: 1,
      deallocs: 0,
      reallocs: 0,
    }
  );
  drop(slab);

  let (zero, zero_counts) = measure(|| ScratchSlab::new(0).unwrap());
  assert_eq!(zero_counts, Counts::default());
  drop(zero);
}

#[test]
fn nothing_allocates_after_new() {
  let mut slab = ScratchSlab::new(64).unwrap();
  let (slab, counts) = measure(|| {
    assert_eq!(slab.len(), 64);
    assert!(!slab.is_empty());

    slab.get_mut()[..12].copy_from_slice(SECRET);

    {
      let mut scope = slab.scope();
      assert_eq!(scope.remaining(), 64);
      assert_eq!(scope.take(0).unwrap().len(), 0);
      scope.take(16).unwrap().fill(0x11);
      assert!(scope.take(100).is_none());
    }

    {
      let mut guard = slab.try_borrow().unwrap();
      assert_eq!(guard.len(), 64);
      let _ = guard[0];
      assert!(slab.try_borrow().is_err());
      guard.scope().take(16).unwrap().fill(0x22);
    }

    let mut slab = slab.with_wipe(true);
    {
      let mut scope = slab.scope();
      scope.take(16).unwrap().fill(0x33);
    }
    slab.get_mut()[..12].copy_from_slice(SECRET);
    {
      let mut guard = slab.try_borrow().unwrap();
      guard[63] = 0x44;
    }
    {
      let mut guard = slab.try_borrow().unwrap();
      guard.scope().take(16).unwrap().fill(0x55);
    }
    slab
  });
  assert_eq!(counts, Counts::default());
  drop(slab);
}

#[test]
fn new_refuses_with_alloc_failed() {
  counting::fail_next_alloc();
  let (res, counts) = measure(|| ScratchSlab::new(64));
  assert_eq!(counts, Counts::default());
  match res {
    Err(failed) => assert_eq!(failed.bytes(), 64),
    Ok(_) => panic!("expected a refusal, got Ok"),
  }
}

#[test]
fn drop_wipes_after_a_forgotten_guard() {
  let slab = ScratchSlab::new(64).unwrap().with_wipe(true);
  let mut guard = slab.try_borrow().unwrap();
  guard[..SECRET.len()].copy_from_slice(SECRET);
  std::mem::forget(guard);
  // SAFETY: `[0, 12)` was initialized when `ScratchSlab::new` zeroed the
  // buffer and overwritten with `SECRET`, then wiped on drop.
  unsafe { counting::arm_probe(SECRET.len()) };
  drop(slab);
  let wiped = counting::take_probe().expect("probe caught the freed slab");
  assert_eq!(&wiped[..SECRET.len()], &[0; 12]);
}

#[test]
fn drop_wipes_the_mark() {
  let mut wiping = ScratchSlab::new(64).unwrap().with_wipe(true);
  wiping
    .scope()
    .take(SECRET.len())
    .unwrap()
    .copy_from_slice(SECRET);
  // SAFETY: `[0, 12)` was initialized when `ScratchSlab::new` zeroed the
  // buffer and overwritten with `SECRET`, then wiped on drop.
  unsafe { counting::arm_probe(SECRET.len()) };
  drop(wiping);
  let wiped = counting::take_probe().expect("probe caught the freed slab");
  assert_eq!(&wiped[..SECRET.len()], &[0; 12]);

  let mut unwiped = ScratchSlab::new(64).unwrap();
  unwiped
    .scope()
    .take(SECRET.len())
    .unwrap()
    .copy_from_slice(SECRET);
  // SAFETY: `[0, 12)` holds `SECRET`, initialized.
  unsafe { counting::arm_probe(SECRET.len()) };
  drop(unwiped);
  let kept = counting::take_probe().expect("probe caught the freed slab");
  assert_eq!(&kept[..SECRET.len()], SECRET);
}

#[test]
fn new_past_address_space_refuses_without_allocating() {
  let (res, counts) = measure(|| ScratchSlab::new(usize::MAX));
  assert_eq!(counts, Counts::default());
  match res {
    Err(failed) => assert_eq!(failed.bytes(), usize::MAX),
    Ok(_) => panic!("expected refusal, got Ok"),
  }
}
