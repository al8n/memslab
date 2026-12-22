use std::string::ToString;

use super::{
  AllocFailed, BadAlign, BuildError, CheckoutError, ClassFault, FillError, LeaseError, LockRefused,
  NoSpace, Oversize, RelocateError, TooManyClasses, Underflow,
};
use crate::SizeClass;

#[test]
fn oversize_display_and_accessors() {
  let o = Oversize::new(17, 16);
  assert_eq!((o.requested(), o.limit()), (17, 16));
  assert_eq!(
    CheckoutError::Oversize(o).to_string(),
    "requested 17 bytes, above the limit of 16"
  );
}

#[test]
fn alloc_failed_display_and_accessor() {
  assert_eq!(AllocFailed::new(4096).bytes(), 4096);
  assert_eq!(
    AllocFailed::new(4096).to_string(),
    "the allocator refused 4096 bytes"
  );
  assert_eq!(
    CheckoutError::Alloc(AllocFailed::new(4096)).to_string(),
    "the allocator refused 4096 bytes"
  );
}

#[test]
fn no_space_display_and_accessors() {
  let n = NoSpace::new(10, 3);
  assert_eq!((n.requested(), n.available()), (10, 3));
  assert_eq!(
    LeaseError::NoSpace(n).to_string(),
    "needs 10 bytes of spare capacity, 3 available"
  );
}

#[test]
fn underflow_display_and_accessors() {
  let u = Underflow::new(4, 3);
  assert_eq!((u.requested(), u.available()), (4, 3));
  assert_eq!(
    LeaseError::Underflow(u).to_string(),
    "consumes 4 bytes, 3 buffered"
  );
}

#[test]
fn fill_error_display() {
  assert_eq!(
    FillError::Inner("boom").to_string(),
    "the fill closure failed: boom"
  );
  assert_eq!(
    FillError::<&str>::Detached.to_string(),
    "the filled slice does not start at the spare capacity, or is longer than it"
  );
}

#[test]
fn relocate_error_display_and_parts() {
  let e = RelocateError::new(CheckoutError::Alloc(AllocFailed::new(8)), 7_u32);
  assert_eq!(
    e.to_string(),
    "relocation refused: the allocator refused 8 bytes"
  );
  assert_eq!(e.error(), CheckoutError::Alloc(AllocFailed::new(8)));
  assert_eq!(e.into_lease(), 7);
}

#[derive(Debug)]
struct Boom;

impl core::fmt::Display for Boom {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    f.write_str("boom")
  }
}

impl core::error::Error for Boom {}

#[test]
fn fill_error_source_is_the_inner_error() {
  use core::error::Error as _;

  let inner = FillError::Inner(Boom);
  let source = inner.source().expect("`Inner` has its error as the source");
  assert_eq!(source.to_string(), "boom");
  assert!(FillError::<Boom>::Detached.source().is_none());
}

#[test]
fn exhausted_and_no_such_class_display() {
  assert_eq!(
    CheckoutError::Exhausted(SizeClass::new(2).unwrap()).to_string(),
    "size class 2 has no free slot"
  );
  assert_eq!(
    CheckoutError::NoSuchClass(SizeClass::new(7).unwrap()).to_string(),
    "the pool has no size class 7"
  );
}

#[test]
fn build_error_display() {
  let cases = [
    (
      BuildError::NoClasses,
      "the configuration resolves to no size class",
    ),
    (
      BuildError::TooManyClasses(TooManyClasses::new(9)),
      "9 size classes, above the limit of 8",
    ),
    (
      BuildError::SlotAlign(BadAlign::new(3000)),
      "slot alignment 3000 is not a power of two of at least 4096",
    ),
    (
      BuildError::SlotSize(ClassFault::new(0, 0, 1)),
      "class 0: slot size 0 is zero, or rounds up past u32::MAX",
    ),
    (
      BuildError::SlotNotAligned(ClassFault::new(1, 5000, 2)),
      "class 1: slot size 5000 is not a multiple of the slot alignment",
    ),
    (
      BuildError::SlotCount(ClassFault::new(2, 4096, 0)),
      "class 2: 0 slots, outside 1 to 32768",
    ),
    (
      BuildError::ClassOrder(ClassFault::new(1, 4096, 2)),
      "class 1: slot size 4096 is not above the class before it",
    ),
    (
      BuildError::ArenaTooLarge(ClassFault::new(0, 1_048_576, 4096)),
      "class 0: 4096 slots of 1048576 bytes exceed isize::MAX",
    ),
    (
      BuildError::Alloc(ClassFault::new(0, 4096, 2)),
      "class 0: the allocator refused 2 slots of 4096 bytes",
    ),
    (
      BuildError::Lock(LockRefused::new(13_631_488, Some(8_388_608))),
      "locking the arenas needs 13631488 bytes, and RLIMIT_MEMLOCK allows this process 8388608 bytes in all",
    ),
    (
      BuildError::Lock(LockRefused::new(4096, None)),
      "locking the arenas needs 4096 bytes, and RLIMIT_MEMLOCK allows this process any amount",
    ),
    (
      BuildError::LockUnsupported,
      "arenas can be locked into memory only with `std` on Linux",
    ),
  ];
  for (error, display) in cases {
    assert_eq!(error.to_string(), display);
  }
}

#[test]
fn build_error_payload_accessors() {
  assert_eq!(TooManyClasses::new(9).given(), 9);
  assert_eq!(BadAlign::new(3000).align(), 3000);
  let fault = ClassFault::new(3, 8192, 17);
  assert_eq!(
    (fault.position(), fault.slot_size(), fault.slots()),
    (3, 8192, 17)
  );
  let refused = LockRefused::new(65_536, Some(4096));
  assert_eq!((refused.needed(), refused.allowed()), (65_536, Some(4096)));
}

#[cfg(any(feature = "std", feature = "alloc"))]
#[test]
fn scratch_busy_display() {
  assert_eq!(
    super::ScratchBusy.to_string(),
    "the scratch slab is already borrowed"
  );
}

#[cfg(any(feature = "std", feature = "alloc"))]
#[test]
fn vec_cache_error_display() {
  let cfg = crate::VecCacheConfig::new(0, 64).with_max_capacity(32);
  assert_eq!(
    super::VecCacheError::Config(cfg).to_string(),
    "a vec cache needs a nonzero count and capacity, and a cap of at least the capacity: count 0, capacity 64, cap 32"
  );
  assert_eq!(
    super::VecCacheError::Alloc(AllocFailed::new(4096)).to_string(),
    "the allocator refused 4096 bytes"
  );
}
