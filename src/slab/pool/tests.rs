use std::{format, rc::Rc, vec, vec::Vec};

use super::{ClassStats, LocalSlabPool};
use crate::{
  CheckoutError, ClassSpec, HeapFallback, Oversize, PoolConfig, SizeClass, SlabLease, SlotId,
  Trimmed, slab::memory::TRIMS,
};

/// A pool of `classes`, with `fallback`.
fn p(classes: &[ClassSpec], fallback: HeapFallback) -> LocalSlabPool {
  LocalSlabPool::new(
    PoolConfig::new()
      .with_classes(classes)
      .with_heap_fallback(fallback),
  )
  .unwrap()
}

/// A pool of the default classes.
fn default_pool() -> LocalSlabPool {
  LocalSlabPool::new(PoolConfig::new()).unwrap()
}

fn c(index: usize) -> SizeClass {
  SizeClass::new(index).unwrap()
}

fn oversize(requested: usize, limit: usize) -> CheckoutError {
  CheckoutError::Oversize(Oversize::new(requested, limit))
}

/// The error of a checkout that must be refused.
fn refused(result: Result<SlabLease, CheckoutError>) -> CheckoutError {
  result.err().unwrap()
}

#[test]
fn new_builds_the_default_classes() {
  let pool = default_pool();
  let classes: Vec<_> = pool.classes().collect();
  assert_eq!(pool.classes().len(), 4);
  assert_eq!(
    classes,
    [
      (c(0), ClassSpec::new(4 << 10, 256)),
      (c(1), ClassSpec::new(16 << 10, 256)),
      (c(2), ClassSpec::new(64 << 10, 64)),
      (c(3), ClassSpec::new(256 << 10, 16)),
    ]
  );
  assert_eq!(pool.slot_align(), 4096);
  assert!(pool.arena_align().is_power_of_two() && pool.arena_align() >= 4096);
  assert!(!pool.zeroize_on_return());
  let wiping = LocalSlabPool::new(PoolConfig::new().with_zeroize_on_return(true)).unwrap();
  assert!(wiping.zeroize_on_return());
}

#[test]
fn checkout_takes_the_smallest_class_that_fits() {
  let pool = default_pool();
  for (min_len, cap) in [(0, 4096), (4096, 4096), (4097, 16384), (262_144, 262_144)] {
    let lease = pool.checkout(min_len).unwrap();
    assert_eq!(lease.capacity(), cap, "{min_len}");
    assert!(!lease.is_heap());
  }
}

#[test]
fn checkout_class_serves_the_class_class_for_names() {
  let pool = default_pool();
  let class = pool.class_for(16384).unwrap();
  assert_eq!(class, c(1));
  assert_eq!(pool.checkout_class(class).unwrap().capacity(), 16384);
}

#[test]
fn fallback_table_never() {
  let pool = p(&[ClassSpec::new(4096, 1)], HeapFallback::Never);
  assert_eq!(refused(pool.checkout(5000)), oversize(5000, 4096));
  let first = pool.checkout(0).unwrap();
  assert_eq!(refused(pool.checkout(0)), CheckoutError::Exhausted(c(0)));
  drop(first);
  // The refusal was due: with the slot back, the same checkout is served.
  assert!(pool.checkout(0).is_ok());
}

#[test]
fn fallback_table_oversize() {
  let pool = p(&[ClassSpec::new(4096, 1)], HeapFallback::Oversize);
  let heap = pool.checkout(5000).unwrap();
  assert!(heap.is_heap());
  assert_eq!(heap.capacity(), 5000);
  assert_eq!(pool.oversize_fallbacks(), 1);
  let capped = LocalSlabPool::new(
    PoolConfig::new()
      .with_classes(&[ClassSpec::new(4096, 1)])
      .with_heap_fallback(HeapFallback::Oversize)
      .with_max_heap_len(8192),
  )
  .unwrap();
  assert_eq!(refused(capped.checkout(9000)), oversize(9000, 8192));
  assert!(capped.checkout(8192).unwrap().is_heap());
  let first = pool.checkout(0).unwrap();
  assert_eq!(refused(pool.checkout(0)), CheckoutError::Exhausted(c(0)));
  assert_eq!(pool.stats(c(0)).unwrap().fallbacks(), 0);
  drop(first);
}

#[test]
fn fallback_table_oversize_and_exhausted() {
  let pool = p(
    &[ClassSpec::new(4096, 1)],
    HeapFallback::OversizeAndExhausted,
  );
  let first = pool.checkout(0).unwrap();
  let heap = pool.checkout(0).unwrap();
  assert!(heap.is_heap());
  assert_eq!(heap.capacity(), 4096);
  assert_eq!(pool.stats(c(0)).unwrap().fallbacks(), 1);
  let capped = LocalSlabPool::new(
    PoolConfig::new()
      .with_classes(&[ClassSpec::new(4096, 1)])
      .with_max_heap_len(4095),
  )
  .unwrap();
  let held = capped.checkout(0).unwrap();
  assert_eq!(refused(capped.checkout(0)), CheckoutError::Exhausted(c(0)));
  assert_eq!(capped.stats(c(0)).unwrap().fallbacks(), 0);
  drop(held);
  let big = pool.checkout(5000).unwrap();
  assert!(big.is_heap());
  assert_eq!(pool.oversize_fallbacks(), 1);
  drop(first);
}

/// A slot or nothing, under every fallback, and no fallback is counted.
#[test]
fn checkout_slot_never_leaves_the_class() {
  for fallback in [
    HeapFallback::Never,
    HeapFallback::Oversize,
    HeapFallback::OversizeAndExhausted,
  ] {
    let pool = p(
      &[ClassSpec::new(4096, 1), ClassSpec::new(8192, 1)],
      fallback,
    );
    let first = pool.checkout_slot(c(0)).unwrap();
    assert_eq!(first.slot(), Some((c(0), SlotId::new(0))));
    assert_eq!((first.capacity(), first.len()), (4096, 0));
    // The class is empty now. The larger class does not help out.
    assert!(pool.checkout_slot(c(0)).is_none());
    assert!(pool.checkout_slot(c(7)).is_none());
    assert_eq!(pool.stats(c(0)).unwrap().fallbacks(), 0);
    assert_eq!(pool.stats(c(1)).unwrap().free(), 1);
    assert_eq!(pool.oversize_fallbacks(), 0);
    drop(first);
    // The refusal was due: with the slot back, the class serves it again.
    assert!(pool.checkout_slot(c(0)).is_some());
  }
}

/// Checkouts, returns and trims in a random order, on hosts with pages of 4,
/// 16 and 64 KiB: after each step, every lease has every byte it wrote. Where
/// the arenas are mapped, the host's own page counts.
#[test]
fn trims_between_checkouts_and_returns_touch_no_lease() {
  let classes = [
    ClassSpec::new(4096, 20),
    ClassSpec::new(12 << 10, 8),
    ClassSpec::new(20 << 10, 7),
  ];
  let steps = if cfg!(miri) { 80 } else { 800 };
  for page in [4 << 10, 16 << 10, 64 << 10] {
    let config = PoolConfig::new()
      .with_classes(&classes)
      .resolve_with_page(page)
      .unwrap();
    let pool = LocalSlabPool::from_resolved(&config).unwrap();
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut below = |n: usize| {
      state ^= state << 13;
      state ^= state >> 7;
      state ^= state << 17;
      (state >> 8) as usize % n
    };
    let mut live: Vec<(SlabLease, u8)> = Vec::new();
    let mut gone = 0;
    for step in 0..steps {
      // The pool fills for 40 steps, then drains for 40.
      let fills = step / 40 % 2 == 0;
      let turn = below(4);
      if turn == 3 {
        gone += pool.trim(below(4) as u16).bytes();
      } else if (turn < 2) == fills {
        if let Some(mut lease) = pool.checkout_slot(c(below(3))) {
          let byte = (step % 255) as u8 + 1;
          let full = vec![byte; lease.capacity()];
          lease.extend_from_slice(&full).unwrap();
          live.push((lease, byte));
        }
      } else if !live.is_empty() {
        drop(live.swap_remove(below(live.len())));
      }
      for (lease, byte) in &live {
        let kept = lease
          .data()
          .chunks(4096)
          .all(|block| block == [*byte; 4096]);
        assert!(kept, "page {page}, step {step}: {lease:?}");
      }
    }
    assert_eq!(
      gone > 0,
      TRIMS,
      "page {page}: the trims had something to take"
    );
  }
}

/// A trim changes neither what is free nor which slots there are.
#[test]
fn a_trim_leaves_every_slot_usable() {
  let pool = p(&[ClassSpec::new(4096, 3)], HeapFallback::Never);
  let held: Vec<SlabLease> = (0..3).map(|_| pool.checkout(0).unwrap()).collect();
  assert_eq!(pool.trim(0), Trimmed::default(), "no slot is free");
  drop(held);
  pool.trim(1);
  assert_eq!(pool.stats(c(0)).unwrap().free(), 3);
  let mut held: Vec<SlabLease> = (0..3).map(|_| pool.checkout(0).unwrap()).collect();
  let mut ids: Vec<u16> = held
    .iter()
    .map(|lease| lease.slot().unwrap().1.get())
    .collect();
  ids.sort_unstable();
  assert_eq!(ids, [0, 1, 2]);
  for lease in &mut held {
    lease.extend_from_slice(b"again").unwrap();
    assert_eq!(lease.data(), b"again");
  }
}

#[test]
fn a_request_that_fits_a_class_ignores_max_heap_len() {
  let pool = LocalSlabPool::new(PoolConfig::new().with_max_heap_len(0)).unwrap();
  assert!(!pool.checkout(100).unwrap().is_heap());
  assert!(!pool.checkout(262_144).unwrap().is_heap());
  // The limit is the pool's ceiling, the largest slot, and not 0.
  assert_eq!(refused(pool.checkout(300_000)), oversize(300_000, 262_144));
}

#[test]
fn size_class_from_another_pool() {
  let eight: Vec<ClassSpec> = (1..=8).map(|k| ClassSpec::new(4096 * k, 1)).collect();
  let p8 = p(&eight, HeapFallback::Never);
  let p2 = p(
    &[ClassSpec::new(4096, 1), ClassSpec::new(8192, 1)],
    HeapFallback::Never,
  );
  // Every class of a pool of `MAX_CLASSES` has a name, and they count up.
  assert_eq!(p8.classes().len(), 8);
  assert!(p8.classes().map(|(class, _)| class.index()).eq(0..8));
  let c5 = p8.classes().nth(5).unwrap().0;
  let c1 = p8.classes().nth(1).unwrap().0;
  assert_eq!(
    refused(p2.checkout_class(c5)),
    CheckoutError::NoSuchClass(c5)
  );
  assert_eq!(p2.stats(c5), None);
  assert_eq!(p2.checkout_class(c1).unwrap().capacity(), 8192);
}

#[test]
fn stats_count_slots_free_and_fallbacks() {
  let pool = default_pool();
  let a = pool.checkout(0).unwrap();
  let b = pool.checkout(0).unwrap();
  assert_eq!(
    pool.stats(c(0)),
    Some(ClassStats {
      slots: 256,
      free: 254,
      fallbacks: 0
    })
  );
  let stats = pool.stats(c(0)).unwrap();
  assert_eq!(
    (stats.slots(), stats.free(), stats.fallbacks()),
    (256, 254, 0)
  );
  drop((a, b));
  assert_eq!(pool.stats(c(0)).unwrap().free(), 256);
}

#[test]
fn relocate_within_capacity_compacts_in_place() {
  let pool = default_pool();
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(b"hello").unwrap();
  lease.consume(1).unwrap();
  let slot = lease.slot();
  let lease = lease.relocate(10).unwrap();
  assert_eq!(lease.slot(), slot);
  assert_eq!(lease.data(), b"ello");
  assert_eq!((lease.capacity(), lease.spare_len()), (4096, 4092));
}

#[test]
fn relocate_grows_to_a_larger_class() {
  let pool = default_pool();
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(b"hello").unwrap();
  assert_eq!(pool.stats(c(0)).unwrap().free(), 255);
  let lease = lease.relocate(5000).unwrap();
  assert_eq!(lease.slot().map(|(class, _)| class), Some(c(1)));
  assert_eq!(lease.data(), b"hello");
  assert_eq!(pool.stats(c(0)).unwrap().free(), 256);
}

#[test]
fn relocate_grows_to_the_heap() {
  let pool = default_pool();
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(b"hello").unwrap();
  let lease = lease.relocate(300_000).unwrap();
  assert!(lease.is_heap());
  assert_eq!(lease.capacity(), 300_000);
  assert_eq!(lease.data(), b"hello");
}

#[test]
fn relocate_refusal_returns_the_lease_untouched() {
  let pool = p(&[ClassSpec::new(4096, 1)], HeapFallback::Never);
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(b"keep").unwrap();
  let slot = lease.slot();
  let refused = lease.relocate(5000).unwrap_err();
  assert_eq!(refused.error(), oversize(5000, 4096));
  let lease = refused.into_lease();
  assert_eq!(lease.slot(), slot);
  assert_eq!(lease.data(), b"keep");

  let two = p(
    &[ClassSpec::new(4096, 1), ClassSpec::new(8192, 1)],
    HeapFallback::Never,
  );
  let held = two.checkout_class(c(1)).unwrap();
  let small = two.checkout(0).unwrap();
  let refused = small.relocate(5000).unwrap_err();
  assert_eq!(refused.error(), CheckoutError::Exhausted(c(1)));
  drop((held, refused.into_lease()));
}

#[test]
fn relocate_below_len_keeps_every_byte() {
  let pool = default_pool();
  let mut lease = pool.checkout(0).unwrap();
  let bytes = vec![7; 3000];
  lease.extend_from_slice(&bytes).unwrap();
  let lease = lease.relocate(10).unwrap();
  assert_eq!(lease.data(), &bytes[..]);
  assert_eq!(lease.capacity(), 4096);
}

#[cfg(target_pointer_width = "64")]
#[test]
fn lengths_above_u32_max_are_refused_by_the_pool() {
  let pool = default_pool();
  let n = (1_usize << 32) + 5;
  assert_eq!(refused(pool.checkout(n)), oversize(n, 16 << 20));
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(b"abc").unwrap();
  let refused = lease.relocate(n).unwrap_err();
  assert_eq!(refused.error(), oversize(n, 16 << 20));
  let lease = refused.into_lease();
  assert_eq!(lease.data(), b"abc");
  assert_eq!(lease.capacity(), 4096);
}

#[test]
fn into_vec_hands_over_a_heap_backed_lease_without_copy() {
  let pool = p(
    &[ClassSpec::new(4096, 1)],
    HeapFallback::OversizeAndExhausted,
  );
  let mut lease = pool.checkout(5000).unwrap();
  lease.extend_from_slice(b"hello").unwrap();
  lease.consume(1).unwrap();
  lease.compact();
  let ptr = lease.data().as_ptr();
  let v = lease.into_vec().unwrap();
  assert_eq!(v, b"ello");
  assert_eq!(v.as_ptr(), ptr);
  assert_eq!(v.capacity(), 5000);
}

#[test]
fn into_vec_of_a_slab_lease_returns_it_untouched() {
  let pool = default_pool();
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(b"hello").unwrap();
  lease.consume(2).unwrap();
  let before = format!("{lease:?}");
  let lease = lease.into_vec().unwrap_err();
  assert_eq!(format!("{lease:?}"), before);
  assert_eq!(lease.slot(), Some((c(0), SlotId::new(0))));
  assert_eq!(lease.data(), b"llo");
}

#[test]
fn to_vec_copies_and_keeps_the_lease() {
  let pool = default_pool();
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(b"abc").unwrap();
  assert_eq!(lease.to_vec().unwrap(), b"abc");
  assert_eq!(lease.data(), b"abc");
}

#[test]
fn hand_off_idiom_copies_only_slab_leases() {
  let pool = p(
    &[ClassSpec::new(4096, 2)],
    HeapFallback::OversizeAndExhausted,
  );
  let mut slab = pool.checkout(0).unwrap();
  slab.extend_from_slice(b"slab").unwrap();
  let v = slab.into_vec().or_else(|lease| lease.to_vec()).unwrap();
  assert_eq!(v, b"slab");
  // The slot is free again at once.
  assert_eq!(pool.stats(c(0)).unwrap().free(), 2);
  let mut heap = pool.checkout(5000).unwrap();
  heap.extend_from_slice(b"heap").unwrap();
  let ptr = heap.as_ptr();
  let v = heap.into_vec().or_else(|lease| lease.to_vec()).unwrap();
  assert_eq!(v, b"heap");
  assert_eq!(v.as_ptr(), ptr);
}

#[test]
fn pool_from_at_least_zero_serves_one_4096_slot() {
  let pool = p(&[ClassSpec::at_least(0, 1)], HeapFallback::Never);
  let first = pool.checkout(0).unwrap();
  assert_eq!(first.capacity(), 4096);
  assert_eq!(refused(pool.checkout(0)), CheckoutError::Exhausted(c(0)));
}

#[test]
fn pool_debug_prints_its_settings() {
  let pool = p(&[ClassSpec::new(4096, 2)], HeapFallback::Never);
  assert_eq!(
    format!("{pool:?}"),
    format!(
      "LocalSlabPool {{ classes: [ClassSpec {{ size: 4096, slots: 2, at_least: false }}], \
       slot_align: 4096, arena_align: {}, zeroize_on_return: false, heap_fallback: Never, \
       max_heap_len: 16777216, lock: false }}",
      pool.arena_align()
    )
  );
}

#[test]
fn pool_handles_are_neither_send_nor_sync() {
  // The ambiguous-impl trick: `some_item` resolves only while exactly one
  // impl applies, so these calls compile only while `LocalSlabPool` is
  // neither `Send` nor `Sync`.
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

  <LocalSlabPool as AmbiguousIfSend<_>>::some_item();
  <LocalSlabPool as AmbiguousIfSync<_>>::some_item();
  let pool = default_pool();
  let other = pool.clone();
  assert!(Rc::ptr_eq(&pool.0, &other.0));
}

#[test]
fn new_reports_what_resolve_refuses() {
  let config = PoolConfig::new().with_classes(&[ClassSpec::new(0, 1)]);
  assert_eq!(
    LocalSlabPool::new(config).err(),
    Some(config.resolve().unwrap_err())
  );
  let ok = PoolConfig::new().resolve().unwrap();
  let pool = LocalSlabPool::from_resolved(&ok).unwrap();
  assert_eq!(pool.classes().len(), ok.classes().len());
}

#[test]
fn a_dropped_pool_handle_leaves_its_leases_working() {
  let pool = default_pool();
  let mut lease = pool.checkout(0).unwrap();
  drop(pool);
  lease.extend_from_slice(b"still here").unwrap();
  assert_eq!(lease.data(), b"still here");
  let mut lease = lease.relocate(100).unwrap();
  assert_eq!(lease.capacity(), 4096);
  lease.extend_from_slice(b"!").unwrap();
  assert_eq!(lease.data(), b"still here!");
  drop(lease);
}
