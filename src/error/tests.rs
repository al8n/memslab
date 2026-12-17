use std::string::ToString;

use super::{
  AllocFailed, CheckoutError, FillError, LeaseError, NoSpace, Oversize, RelocateError, Underflow,
};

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
