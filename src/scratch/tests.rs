use core::mem;
use std::{format, panic};

use super::{ScratchGuard, ScratchScope, ScratchSlab};
use crate::ScratchBusy;

const SECRET: &[u8; 12] = b"SECRETSECRET";

/// Turns the wipe on without the wipe of the whole buffer that `with_wipe`
/// makes. Bytes past the mark then stay, and show how far a later wipe reaches.
fn wipe_from_here(slab: &mut ScratchSlab) {
  slab.wipe = true;
}

/// Panics, as the user of a scope or a guard may.
fn unwind() {
  panic!("the caller unwinds")
}

#[test]
fn scope_wipes_the_previous_scope_mark() {
  let mut slab = ScratchSlab::new(64).unwrap();
  slab.get_mut().fill(0xBB);
  {
    let mut scope = slab.scope();
    scope.take(SECRET.len()).unwrap().copy_from_slice(SECRET);
  }
  wipe_from_here(&mut slab);
  let mut scope = slab.scope();
  let all = scope.take(64).unwrap();
  assert_eq!(&all[..SECRET.len()], &[0; 12]);
  assert!(all[SECRET.len()..].iter().all(|&b| b == 0xBB));
}

#[test]
fn get_mut_wipes_the_mark_then_marks_the_whole_buffer() {
  let mut slab = ScratchSlab::new(64).unwrap();
  slab.get_mut().fill(0xCC);
  {
    let mut scope = slab.scope();
    scope.take(SECRET.len()).unwrap().copy_from_slice(SECRET);
  }
  wipe_from_here(&mut slab);
  let buf = slab.get_mut();
  assert_eq!(&buf[..SECRET.len()], &[0; 12]);
  assert!(buf[SECRET.len()..].iter().all(|&b| b == 0xCC));
  // Write across the tail; get_mut marked the whole buffer, so the next
  // exclusive access must wipe everything.
  buf[40..52].copy_from_slice(SECRET);
  let mut scope = slab.scope();
  assert!(scope.take(64).unwrap().iter().all(|&b| b == 0));
}

#[test]
fn try_borrow_wipes_the_slab_mark() {
  let mut slab = ScratchSlab::new(64).unwrap();
  slab.get_mut().fill(0xDD);
  {
    let mut scope = slab.scope();
    scope.take(SECRET.len()).unwrap().copy_from_slice(SECRET);
  }
  wipe_from_here(&mut slab);
  let guard = slab.try_borrow().unwrap();
  assert_eq!(&guard[..SECRET.len()], &[0; 12]);
  assert!(guard[SECRET.len()..].iter().all(|&b| b == 0xDD));
}

#[test]
fn guard_without_deref_mut_wipes_only_its_mark() {
  let mut slab = ScratchSlab::new(64).unwrap();
  slab.get_mut().fill(0xAA);
  // With the wipe off, an empty scope lowers the mark and leaves the bytes.
  let _ = slab.scope();
  wipe_from_here(&mut slab);
  {
    let mut guard = slab.try_borrow().unwrap();
    guard.scope().take(16).unwrap().copy_from_slice(&[0x55; 16]);
  }
  let buf = slab.get_mut();
  assert_eq!(&buf[..16], &[0; 16]);
  assert!(buf[16..].iter().all(|&b| b == 0xAA));
}

#[test]
fn guard_with_deref_mut_wipes_the_whole_buffer() {
  let mut slab = ScratchSlab::new(64).unwrap();
  slab.get_mut().fill(0xAA);
  // With the wipe off, an empty scope lowers the mark and leaves the bytes.
  let _ = slab.scope();
  wipe_from_here(&mut slab);
  {
    let mut guard = slab.try_borrow().unwrap();
    assert!(guard.iter().all(|&b| b == 0xAA));
    guard[63] = 0x11;
  }
  // The guard's drop left the mark at `0`, so this borrow wipes nothing: the
  // zeros are the drop's own.
  assert!(slab.try_borrow().unwrap().iter().all(|&b| b == 0));
}

#[test]
fn turning_the_wipe_on_wipes_the_whole_buffer() {
  let mut slab = ScratchSlab::new(64).unwrap();
  slab.get_mut()[52..].copy_from_slice(SECRET);
  slab
    .try_borrow()
    .unwrap()
    .scope()
    .take(12)
    .unwrap()
    .copy_from_slice(SECRET);
  slab.scope().take(4).unwrap().fill(0x11);
  // The mark is down at 4 here, below everything that was written before.
  let mut slab = slab.with_wipe(true);
  assert!(slab.scope().take(64).unwrap().iter().all(|&b| b == 0));
}

#[test]
fn turning_the_wipe_off_runs_the_wipe_that_is_due() {
  let mut slab = ScratchSlab::new(64).unwrap().with_wipe(true);
  slab.scope().take(12).unwrap().copy_from_slice(SECRET);
  let mut slab = slab.with_wipe(false);
  assert!(slab.get_mut().iter().all(|&b| b == 0));

  // Setting it to what it is already changes nothing.
  slab.get_mut()[..12].copy_from_slice(SECRET);
  let mut slab = slab.with_wipe(false);
  assert_eq!(&slab.get_mut()[..12], SECRET);
}

#[test]
fn each_scope_of_one_guard_opens_on_zeros_when_the_wipe_is_on() {
  let slab = ScratchSlab::new(64).unwrap().with_wipe(true);
  let mut guard = slab.try_borrow().unwrap();
  guard.scope().take(12).unwrap().copy_from_slice(SECRET);
  assert!(guard.scope().take(64).unwrap().iter().all(|&b| b == 0));

  guard[40..52].copy_from_slice(SECRET);
  assert!(guard.scope().take(64).unwrap().iter().all(|&b| b == 0));
}

#[test]
fn a_panic_that_unwinds_leaves_the_next_access_on_zeros() {
  let mut slab = ScratchSlab::new(64).unwrap().with_wipe(true);
  let unwound = panic::catch_unwind(panic::AssertUnwindSafe(|| {
    slab.scope().take(12).unwrap().copy_from_slice(SECRET);
    unwind();
  }));
  assert!(unwound.is_err());
  assert!(slab.scope().take(64).unwrap().iter().all(|&b| b == 0));

  let unwound = panic::catch_unwind(panic::AssertUnwindSafe(|| {
    let mut guard = slab.try_borrow().unwrap();
    guard.scope().take(12).unwrap().copy_from_slice(SECRET);
    guard[52..].copy_from_slice(SECRET);
    unwind();
  }));
  assert!(unwound.is_err());
  // The guard's drop ran while unwinding: the slab is free again, and clean.
  assert!(slab.try_borrow().unwrap().iter().all(|&b| b == 0));
}

#[test]
fn scopes_of_one_guard_keep_the_bytes_when_the_wipe_is_off() {
  let slab = ScratchSlab::new(64).unwrap();
  let mut guard = slab.try_borrow().unwrap();
  guard.scope().take(12).unwrap().copy_from_slice(SECRET);
  guard.scope().take(4).unwrap().fill(0x11);
  assert_eq!(&guard[..4], &[0x11; 4]);
  assert_eq!(&guard[4..12], &SECRET[4..]);
}

#[test]
fn forgotten_guard_is_wiped() {
  let mut slab = ScratchSlab::new(64).unwrap().with_wipe(true);
  {
    let mut guard = slab.try_borrow().unwrap();
    guard[..SECRET.len()].copy_from_slice(SECRET);
    guard[48..60].copy_from_slice(SECRET);
    mem::forget(guard);
  }
  let mut scope = slab.scope();
  assert!(scope.take(64).unwrap().iter().all(|&b| b == 0));
}

/// A forgotten guard leaves the buffer borrowed for good. Turning the wipe on
/// or off still reaches all of it.
#[test]
fn turning_the_wipe_after_a_forgotten_guard_wipes_the_whole_buffer() {
  for on in [false, true] {
    let slab = ScratchSlab::new(64).unwrap().with_wipe(!on);
    let mut guard = slab.try_borrow().unwrap();
    guard[..12].copy_from_slice(SECRET);
    guard[52..].copy_from_slice(SECRET);
    mem::forget(guard);
    let mut slab = slab.with_wipe(on);
    // The mark is at 0 now, so `get_mut` wipes nothing: the zeros are
    // `with_wipe`'s own.
    assert!(slab.get_mut().iter().all(|&b| b == 0), "turned to {on}");
  }
}

#[test]
fn wipe_off_keeps_every_byte() {
  let mut slab = ScratchSlab::new(64).unwrap();
  {
    let mut scope = slab.scope();
    scope.take(SECRET.len()).unwrap().copy_from_slice(SECRET);
  }
  assert_eq!(&slab.get_mut()[..SECRET.len()], SECRET);
  {
    let mut guard = slab.try_borrow().unwrap();
    guard[16..28].copy_from_slice(SECRET);
  }
  assert_eq!(&slab.scope().take(28).unwrap()[16..28], SECRET);
}

#[test]
fn second_try_borrow_is_busy_and_wipes_nothing() {
  let slab = ScratchSlab::new(64).unwrap().with_wipe(true);
  let mut guard = slab.try_borrow().unwrap();
  guard[..SECRET.len()].copy_from_slice(SECRET);
  assert_eq!(slab.try_borrow().unwrap_err(), ScratchBusy);
  assert_eq!(&guard[..SECRET.len()], SECRET);
}

#[test]
fn takes_are_disjoint_in_order_and_refusals_change_nothing() {
  let mut slab = ScratchSlab::new(64).unwrap();
  let mut scope = slab.scope();
  assert_eq!(scope.remaining(), 64);

  let empty = scope.take(0).unwrap();
  assert_eq!(empty.len(), 0);
  assert_eq!(scope.remaining(), 64);

  let a = scope.take(12).unwrap();
  let b = scope.take(20).unwrap();
  assert_eq!(scope.remaining(), 32);

  assert!(scope.take(33).is_none());
  assert_eq!(scope.remaining(), 32);

  a.copy_from_slice(SECRET);
  b.fill(0x42);
  let c = scope.take(32).unwrap();
  c.fill(0x99);
  assert_eq!(scope.remaining(), 0);
  assert!(scope.take(1).is_none());
  assert!(scope.take(0).is_some());

  let buf = slab.get_mut();
  assert_eq!(&buf[..12], SECRET);
  assert!(buf[12..32].iter().all(|&x| x == 0x42));
  assert!(buf[32..].iter().all(|&x| x == 0x99));
}

#[test]
fn zero_length_slab() {
  let mut slab = ScratchSlab::new(0).unwrap().with_wipe(true);
  assert_eq!(slab.len(), 0);
  assert!(slab.is_empty());
  assert_eq!(slab.get_mut().len(), 0);
  {
    let mut scope = slab.scope();
    assert_eq!(scope.remaining(), 0);
    assert_eq!(scope.take(0).unwrap().len(), 0);
    assert!(scope.take(1).is_none());
  }
  {
    let mut guard = slab.try_borrow().unwrap();
    assert_eq!(guard.len(), 0);
    assert!(guard.is_empty());
    assert!(guard.scope().take(1).is_none());
  }
}

#[test]
fn auto_traits() {
  trait AmbiguousIfSync<A> {
    fn some_item() {}
  }
  impl<T: ?Sized> AmbiguousIfSync<()> for T {}
  impl<T: ?Sized + Sync> AmbiguousIfSync<u8> for T {}

  fn assert_send<T: Send + 'static + Unpin>() {}
  assert_send::<ScratchSlab>();
  <ScratchSlab as AmbiguousIfSync<_>>::some_item();

  let _: fn(&ScratchGuard<'_>) = |_| {};
  let _: fn(&ScratchScope<'_>) = |_| {};
}

#[test]
fn debug_prints_no_byte() {
  let mut slab = ScratchSlab::new(64).unwrap();
  slab.get_mut()[..SECRET.len()].copy_from_slice(SECRET);
  let guard = slab.try_borrow().unwrap();
  // `ScratchSlab::Debug` must answer even while a guard is alive.
  let slab_dbg = format!("{slab:?}");
  let guard_dbg = format!("{guard:?}");
  drop(guard);
  let mut scope = slab.scope();
  scope.take(12).unwrap().copy_from_slice(SECRET);
  let scope_dbg = format!("{scope:?}");

  for text in [&slab_dbg, &guard_dbg, &scope_dbg] {
    assert!(!text.contains("SECRET"), "leaked SECRET in {text}");
    assert!(!text.contains("83"), "leaked byte 83 ('S') in {text}");
  }
}

#[test]
#[allow(clippy::forget_non_drop)]
fn forgotten_scope_still_wipes_what_it_took() {
  let mut slab = ScratchSlab::new(64).unwrap().with_wipe(true);
  {
    let mut scope = slab.scope();
    scope.take(SECRET.len()).unwrap().copy_from_slice(SECRET);
    mem::forget(scope);
  }
  assert!(slab.scope().take(64).unwrap().iter().all(|&b| b == 0));

  {
    let mut guard = slab.try_borrow().unwrap();
    let mut scope = guard.scope();
    scope.take(SECRET.len()).unwrap().copy_from_slice(SECRET);
    mem::forget(scope);
    assert!(guard.scope().take(64).unwrap().iter().all(|&b| b == 0));
  }
}
