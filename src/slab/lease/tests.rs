use core::mem::MaybeUninit;
use std::{format, panic, rc::Rc, vec, vec::Vec};

use super::{Backing, PoolInner, SharedLease, SlabLease, heap_parts};
use crate::{
  BufLease, BufPool, CheckoutError, ClassSpec, FillError, LeaseError, LocalSlabPool, NoSpace,
  PoolConfig, SizeClass, SlotId, Underflow,
};

/// The shared core of a pool with `classes`, wiping on return if `zeroize`.
fn inner(classes: &[ClassSpec], zeroize: bool) -> Rc<PoolInner> {
  let config = PoolConfig::new()
    .with_classes(classes)
    .with_zeroize_on_return(zeroize)
    .resolve()
    .unwrap();
  Rc::new(PoolInner::new(&config).unwrap())
}

/// Two slots of 4096 bytes, with no wipe.
fn two() -> Rc<PoolInner> {
  inner(&[ClassSpec::new(4096, 2)], false)
}

fn c0() -> SizeClass {
  SizeClass::new(0).unwrap()
}

/// `checkout_class`'s hit path alone: a lease over a slot of `class`, or
/// `None` when `inner` has no such class or no free slot.
fn pop(inner: &Rc<PoolInner>, class: SizeClass) -> Option<SlabLease> {
  let slot = inner.arenas.get(class)?.pop()?;
  Some(SlabLease::from_slot(inner, slot, class))
}

/// A heap-backed lease of at least `len` bytes, built as the fallbacks build
/// one.
fn heap(inner: &Rc<PoolInner>, len: usize) -> Result<SlabLease, CheckoutError> {
  heap_parts(inner, len).map(SlabLease::from_heap)
}

/// A lease of class 0.
fn lease(inner: &Rc<PoolInner>) -> SlabLease {
  pop(inner, c0()).unwrap()
}

/// A lease of class 0 of `two()`'s kind whose data is `bytes`, with its pool.
fn lease_of(bytes: &[u8]) -> (Rc<PoolInner>, SlabLease) {
  let inner = two();
  let mut l = lease(&inner);
  l.extend_from_slice(bytes).unwrap();
  (inner, l)
}

/// Writes `bytes` at the start of `spare`, and returns them as initialized.
fn write<'a>(spare: &'a mut [MaybeUninit<u8>], bytes: &[u8]) -> &'a mut [u8] {
  spare[..bytes.len()].write_copy_of_slice(bytes)
}

#[test]
fn pop_gives_an_empty_window_over_the_slot() {
  let inner = two();
  let l = lease(&inner);
  assert_eq!((l.capacity(), l.len(), l.spare_len()), (4096, 0, 4096));
  assert!(l.is_empty());
  assert_eq!(l.slot(), Some((c0(), SlotId::new(0))));
  assert!(!l.is_heap());
}

#[test]
fn pop_of_a_missing_class_or_an_empty_arena_is_none() {
  let pool = two();
  assert!(pop(&pool, SizeClass::new(5).unwrap()).is_none());
  let one = inner(&[ClassSpec::new(4096, 1)], false);
  let first = lease(&one);
  assert!(pop(&one, c0()).is_none());
  drop(first);
  assert!(pop(&one, c0()).is_some());
}

#[test]
fn extend_then_data() {
  let (_inner, l) = lease_of(b"hello");
  assert_eq!(l.data(), b"hello");
  assert_eq!((l.len(), l.spare_len()), (5, 4091));
}

#[test]
fn extend_beyond_spare_is_refused_and_changes_nothing() {
  let (_inner, mut l) = lease_of(&vec![0; 4090]);
  assert_eq!(
    l.extend_from_slice(&[1; 7]),
    Err(LeaseError::NoSpace(NoSpace::new(7, 6)))
  );
  assert_eq!(l.len(), 4090);
}

#[test]
fn consume_advances_head_and_rewinds_when_empty() {
  let (_inner, mut l) = lease_of(b"hello");
  l.consume(2).unwrap();
  assert_eq!(l.data(), b"llo");
  assert_eq!(l.spare_len(), 4091);
  l.consume(3).unwrap();
  assert!(l.is_empty());
  assert_eq!(l.spare_len(), 4096);
}

#[test]
fn consume_beyond_data_is_refused() {
  let (_inner, mut l) = lease_of(b"llo");
  assert_eq!(
    l.consume(4),
    Err(LeaseError::Underflow(Underflow::new(4, 3)))
  );
  assert_eq!(l.data(), b"llo");
}

#[test]
fn consume_and_commit_of_usize_max_are_refused() {
  let (_inner, mut l) = lease_of(b"ab");
  assert_eq!(
    l.consume(usize::MAX),
    Err(LeaseError::Underflow(Underflow::new(usize::MAX, 2)))
  );
  // SAFETY: the call is refused, as asserted, so it commits nothing.
  let committed = unsafe { l.commit(usize::MAX) };
  assert_eq!(
    committed,
    Err(LeaseError::NoSpace(NoSpace::new(usize::MAX, 4094)))
  );
  assert_eq!(l.data(), b"ab");
}

#[cfg(target_pointer_width = "64")]
#[test]
fn lengths_above_u32_max_are_refused_not_truncated() {
  let (_inner, mut l) = lease_of(b"abc");
  let n = (1_usize << 32) + 1;
  assert_eq!(
    l.consume(n),
    Err(LeaseError::Underflow(Underflow::new(n, 3)))
  );
  assert_eq!(l.data(), b"abc");
  // SAFETY: the call is refused, as asserted, so it commits nothing.
  let committed = unsafe { l.commit(n) };
  assert_eq!(committed, Err(LeaseError::NoSpace(NoSpace::new(n, 4093))));
  assert_eq!(l.len(), 3);
}

#[test]
fn spare_excludes_the_consumed_prefix_until_compact() {
  let (_inner, mut l) = lease_of(&[9; 250]);
  l.consume(200).unwrap();
  assert_eq!((l.len(), l.spare_len()), (50, 3846));
  l.compact();
  assert_eq!((l.len(), l.spare_len()), (50, 4046));
  assert_eq!(l.data(), &[9; 50]);
}

#[test]
fn compact_moves_overlapping_data_to_the_front() {
  let pattern: Vec<u8> = (0..3000_u32).map(|i| i as u8).collect();
  let (_inner, mut l) = lease_of(&pattern);
  l.consume(1000).unwrap();
  l.compact();
  assert_eq!(l.data(), &pattern[1000..]);
  assert_eq!(l.spare_len(), 2096);
}

#[test]
fn clear_empties_the_window() {
  let (_inner, mut l) = lease_of(b"hello");
  l.clear();
  assert_eq!((l.len(), l.spare_len()), (0, 4096));
}

#[test]
fn commit_marks_written_spare_bytes() {
  let inner = two();
  let mut l = lease(&inner);
  l.spare_mut()[..3].write_copy_of_slice(b"abc");
  // SAFETY: the line above initialized the first three bytes of the spare.
  let committed = unsafe { l.commit(3) };
  assert_eq!(committed, Ok(()));
  assert_eq!(l.data(), b"abc");
}

#[test]
fn commit_beyond_spare_is_refused() {
  let inner = two();
  let mut l = lease(&inner);
  // SAFETY: the call is refused, as asserted, so it commits nothing.
  let committed = unsafe { l.commit(4097) };
  assert_eq!(
    committed,
    Err(LeaseError::NoSpace(NoSpace::new(4097, 4096)))
  );
  assert_eq!(l.len(), 0);
}

#[test]
fn zero_length_operations_change_nothing() {
  let (_inner, mut l) = lease_of(b"ab");
  assert_eq!(l.extend_from_slice(&[]), Ok(()));
  assert_eq!(l.consume(0), Ok(()));
  // SAFETY: committing zero bytes vouches for no byte.
  let committed = unsafe { l.commit(0) };
  assert_eq!(committed, Ok(()));
  assert_eq!(l.fill_with::<(), _>(|spare| Ok(write(spare, &[]))), Ok(0));
  assert_eq!(l.data(), b"ab");
}

#[test]
fn full_lease_refuses_every_write() {
  let (_inner, mut l) = lease_of(&[1; 4096]);
  assert_eq!(
    l.extend_from_slice(&[1]),
    Err(LeaseError::NoSpace(NoSpace::new(1, 0)))
  );
  // SAFETY: the call is refused, as asserted, so it commits nothing.
  let committed = unsafe { l.commit(1) };
  assert_eq!(committed, Err(LeaseError::NoSpace(NoSpace::new(1, 0))));
  assert_eq!(l.fill_with::<(), _>(|spare| Ok(write(spare, &[]))), Ok(0));
  assert_eq!(l.len(), 4096);
}

#[test]
fn fill_with_commits_a_prefix() {
  let inner = two();
  let mut l = lease(&inner);
  assert_eq!(
    l.fill_with::<(), _>(|spare| Ok(write(spare, b"wxyz"))),
    Ok(4)
  );
  assert_eq!(l.data(), b"wxyz");
}

#[test]
fn fill_with_detached_commits_nothing() {
  let inner = two();
  let mut l = lease(&inner);
  assert_eq!(
    l.fill_with::<(), _>(|_| Ok(&mut [])),
    Err(FillError::Detached)
  );
  assert_eq!(l.len(), 0);
}

#[test]
fn fill_with_offset_slice_is_detached() {
  let inner = two();
  let mut l = lease(&inner);
  assert_eq!(
    l.fill_with::<(), _>(|spare| Ok(&mut write(spare, b"abc")[1..])),
    Err(FillError::Detached)
  );
  assert_eq!(l.len(), 0);
}

#[test]
fn fill_with_error_commits_nothing() {
  let inner = two();
  let mut l = lease(&inner);
  assert_eq!(
    l.fill_with(|spare| {
      let _ = write(spare, b"xy");
      Err("boom")
    }),
    Err(FillError::Inner("boom"))
  );
  assert_eq!(l.len(), 0);
}

#[test]
fn fill_with_unwinding_closure_leaves_the_lease_unchanged() {
  let (_inner, mut l) = lease_of(b"ab");
  let unwound = panic::catch_unwind(panic::AssertUnwindSafe(|| {
    l.fill_with::<(), _>(|spare| {
      let _ = write(spare, b"xy");
      panic!("the fill closure unwinds")
    })
  }));
  assert!(unwound.is_err());
  assert_eq!(l.data(), b"ab");
  assert_eq!(l.spare_len(), 4094);
  assert_eq!(l.extend_from_slice(b"c"), Ok(()));
  assert_eq!(l.data(), b"abc");
}

#[test]
fn data_mut_writes_in_place() {
  let (_inner, mut l) = lease_of(b"abc");
  l.data_mut()[1] = b'X';
  assert_eq!(l.data(), b"aXc");
}

#[test]
fn drop_returns_the_slot_to_its_arena() {
  let inner = two();
  let a = lease(&inner);
  assert_eq!(a.slot(), Some((c0(), SlotId::new(0))));
  assert_eq!(inner.arenas().get(c0()).unwrap().free(), 1);
  drop(a);
  assert_eq!(inner.arenas().get(c0()).unwrap().free(), 2);
  let b = lease(&inner);
  assert_eq!(b.slot(), Some((c0(), SlotId::new(0))));
}

#[test]
fn heap_backed_lease_has_its_vecs_capacity() {
  let inner = two();
  let mut h = heap(&inner, 5000).unwrap();
  assert!(h.is_heap());
  assert_eq!(h.slot(), None);
  assert_eq!(h.capacity(), 5000);
  h.extend_from_slice(b"hello").unwrap();
  h.consume(2).unwrap();
  h.compact();
  assert_eq!(h.data(), b"llo");
  assert_eq!(h.spare_len(), 4997);
  // Its drop frees the buffer with the layout it was allocated with, which
  // miri checks.
  drop(h);
}

#[test]
fn heap_lease_of_zero_bytes_is_sound() {
  let inner = two();
  let mut h = heap(&inner, 0).unwrap();
  assert_eq!(h.capacity(), 0);
  assert!(h.data().is_empty());
  assert_eq!(
    h.extend_from_slice(&[1]),
    Err(LeaseError::NoSpace(NoSpace::new(1, 0)))
  );
  assert_eq!(h.fill_with::<(), _>(|spare| Ok(write(spare, &[]))), Ok(0));
  drop(h);
}

#[test]
fn wipe_on_return_zeroes_the_committed_prefix() {
  for zeroize in [true, false] {
    let inner = inner(&[ClassSpec::new(4096, 2)], zeroize);
    let mut a = lease(&inner);
    a.extend_from_slice(b"SECRET").unwrap();
    a.consume(6).unwrap();
    a.extend_from_slice(b"x").unwrap();
    drop(a);
    let mut b = lease(&inner);
    assert_eq!(b.slot(), Some((c0(), SlotId::new(0))));
    let spare = b.spare_mut();
    // SAFETY: the previous lease of this slot committed these six bytes, and
    // the wipe, when on, wrote zeroes over them, so they are initialized.
    let seen = unsafe { spare[..6].assume_init_ref() };
    let want: &[u8] = if zeroize { &[0; 6] } else { b"xECRET" };
    assert_eq!(seen, want, "zeroize: {zeroize}");
  }
}

#[test]
fn as_ptr_is_the_slot_start_across_consume_compact_and_moves() {
  let inner = two();
  let mut l = lease(&inner);
  let p = l.as_ptr();
  l.extend_from_slice(b"hello").unwrap();
  l.consume(2).unwrap();
  assert_eq!(l.as_ptr(), p);
  assert_eq!(l.data().as_ptr().addr(), p.addr() + 2);
  l.compact();
  assert_eq!(l.data().as_ptr(), p);
  let mut v = Vec::new();
  v.push(l);
  // Growing the `Vec` moves the lease value.
  v.reserve(64);
  assert_eq!(v[0].as_ptr(), p);
  assert_eq!(v[0].as_mut_ptr().addr(), p.addr());
}

#[test]
fn debug_prints_no_bytes() {
  let (inner, l) = lease_of(b"secret");
  assert_eq!(
    format!("{l:?}"),
    "SlabLease { backing: \"slab\", slot: Some((SizeClass(0), SlotId(0))), head: 0, end: 6, \
     cap: 4096, hwm: 6, zeroize: false }"
  );
  let h = heap(&inner, 5000).unwrap();
  assert_eq!(
    format!("{h:?}"),
    "SlabLease { backing: \"heap\", slot: None, head: 0, end: 0, cap: 5000, hwm: 0, zeroize: \
     false }"
  );
}

#[cfg(target_pointer_width = "64")]
#[test]
fn lease_is_56_bytes() {
  assert_eq!(
    (size_of::<SlabLease>(), size_of::<Option<SlabLease>>()),
    (56, 56)
  );
}

/// U8's premise: a detached lease owns no byte, so its wipe touches none,
/// even when its pool wipes.
#[test]
fn a_detached_lease_wipes_nothing() {
  let inner = inner(&[ClassSpec::new(4096, 1)], true);
  let mut h = heap(&inner, 64).unwrap();
  h.extend_from_slice(&[0xAB; 16]).unwrap();
  // As `into_vec` leaves a lease, once its buffer belongs to a `Vec`.
  h.backing = Backing::Detached;
  h.wipe_if_asked();
  assert_eq!(h.data(), [0xAB; 16]);
  // The buffer back to the lease, so its drop frees it.
  h.backing = Backing::Heap;
}

#[test]
fn lease_is_static_unpin_and_neither_send_nor_sync() {
  // The ambiguous-impl trick: `some_item` resolves only while exactly one
  // impl applies, so these calls compile only while a lease is neither `Send`
  // nor `Sync`.
  trait AmbiguousIfSend<A> {
    fn some_item() {}
  }
  impl<T: ?Sized> AmbiguousIfSend<()> for T {}
  impl<T: ?Sized + Send> AmbiguousIfSend<u8> for T {}
  trait AmbiguousIfSync<A> {
    fn some_item() {}
  }
  impl<T: ?Sized> AmbiguousIfSync<()> for T {}
  impl<T: ?Sized + Sync> AmbiguousIfSync<u16> for T {}
  fn static_unpin<T: 'static + Unpin>() {}

  static_unpin::<SlabLease>();
  <SlabLease as AmbiguousIfSend<_>>::some_item();
  <SlabLease as AmbiguousIfSync<_>>::some_item();
  static_unpin::<SharedLease>();
  <SharedLease as AmbiguousIfSend<_>>::some_item();
  <SharedLease as AmbiguousIfSync<_>>::some_item();
}

#[test]
fn leases_outlive_their_pool_handle() {
  let inner = two();
  let mut l = lease(&inner);
  drop(inner);
  l.extend_from_slice(b"after").unwrap();
  assert_eq!(l.data(), b"after");
  // The lease holds the last `Rc`: its drop returns the slot, then frees the
  // arenas. miri reports a leak or a use-after-free if either goes wrong.
  drop(l);
}

// The two tests below are the pool's. They live here because each needs an
// `unsafe` block, which only a capsule's module may hold: a call of the trait's
// `commit`, and a read of the stale tail a `Vec` was handed with.

#[test]
fn trait_methods_forward_to_the_inherent_ones() {
  fn write_through<L: BufLease>(lease: &mut L) {
    lease.extend_from_slice(b"ab").unwrap();
    lease.spare_mut()[..1].write_copy_of_slice(b"c");
    // SAFETY: the line above initialized the first byte of the spare.
    let committed = unsafe { lease.commit(1) };
    committed.unwrap();
    let filled = lease.fill_with(|spare| Ok::<_, ()>(spare[..1].write_copy_of_slice(b"d")));
    assert_eq!(filled, Ok(1));
    lease.consume(1).unwrap();
    lease.data_mut()[0] = b'B';
    lease.compact();
  }
  let pool = LocalSlabPool::new(PoolConfig::new()).unwrap();
  let mut s = <LocalSlabPool as BufPool>::checkout(&pool, 10).unwrap();
  write_through(&mut s);
  assert_eq!(BufLease::data(&s), b"Bcd");
  assert_eq!(BufLease::capacity(&s), 4096);
  assert_eq!((BufLease::len(&s), BufLease::spare_len(&s)), (3, 4093));
  BufLease::clear(&mut s);
  assert!(BufLease::is_empty(&s));
  let s = BufLease::relocate(s, 5000).unwrap();
  assert_eq!(s.capacity(), 16384);
}

#[test]
fn into_vec_wipes_the_stale_tail_when_asked() {
  for zeroize in [true, false] {
    let pool = LocalSlabPool::new(
      PoolConfig::new()
        .with_classes(&[ClassSpec::new(4096, 1)])
        .with_zeroize_on_return(zeroize),
    )
    .unwrap();
    let mut lease = pool.checkout(5000).unwrap();
    assert!(lease.is_heap());
    lease.extend_from_slice(b"secret!!").unwrap();
    lease.consume(3).unwrap();
    let mut v = lease.into_vec().unwrap();
    assert_eq!(v, b"ret!!");
    let tail = &v.spare_capacity_mut()[..3];
    // SAFETY: the lease committed `[0, 8)` before `into_vec`, so the stale
    // tail `[5, 8)` is initialized, whether or not the wipe zeroed it.
    let tail = unsafe { tail.assume_init_ref() };
    let want: &[u8] = if zeroize { &[0; 3] } else { b"t!!" };
    assert_eq!(tail, want, "zeroize: {zeroize}");
  }
}

#[test]
fn fallback_and_oversize_counters_saturate_at_u32_max() {
  let pool = two();
  pool.exhausted[0].set(u32::MAX);
  pool.count_fallback(c0());
  assert_eq!(pool.fallbacks(c0()), u32::MAX);

  pool.oversize.set(u32::MAX);
  pool.count_oversize();
  assert_eq!(pool.oversize_fallbacks(), u32::MAX);
}

#[test]
fn compacting_slab_relocate_keeps_hwm() {
  let pool = inner(&[ClassSpec::new(4096, 1)], true);
  let mut l = lease(&pool);
  l.extend_from_slice(b"SECRETSECRET").unwrap();
  l.consume(6).unwrap();
  let moved = l.relocate(10).unwrap();
  assert_eq!(moved.data(), b"SECRET");
  assert_eq!(moved.hwm, 12);
}
