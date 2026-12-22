use core::mem;
use std::{format, panic};

use super::{ScratchGuard, ScratchScope, ScratchSlab};
use crate::ScratchBusy;

const SECRET: &[u8; 12] = b"SECRETSECRET";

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
  let mut slab = slab.with_wipe(true);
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
  let mut slab = slab.with_wipe(true);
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
  let slab = slab.with_wipe(true);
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
  let mut slab = slab.with_wipe(true);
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
  let slab = slab.with_wipe(true);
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
fn guard_writes_are_wiped_by_a_later_with_wipe() {
  // Through a scope: the guard hands its mark to the slab.
  let slab = ScratchSlab::new(64).unwrap();
  slab
    .try_borrow()
    .unwrap()
    .scope()
    .take(12)
    .unwrap()
    .copy_from_slice(SECRET);
  let mut slab = slab.with_wipe(true);
  assert!(slab.scope().take(64).unwrap().iter().all(|&b| b == 0));

  // Through `DerefMut`: the whole buffer counts as written.
  let slab = ScratchSlab::new(64).unwrap();
  slab.try_borrow().unwrap()[52..].copy_from_slice(SECRET);
  let mut slab = slab.with_wipe(true);
  assert!(slab.scope().take(64).unwrap().iter().all(|&b| b == 0));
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
  drop(guard);
  // The highest mark of the two scopes is what a later wipe covers.
  let mut slab = slab.with_wipe(true);
  assert!(slab.scope().take(64).unwrap().iter().all(|&b| b == 0));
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
