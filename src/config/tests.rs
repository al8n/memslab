use std::format;

use super::{ClassSpec, HeapFallback, PoolConfig, ResolvedConfig, SizeClass, SlotId};
use crate::{BadAlign, BuildError, ClassFault, TooManyClasses};

#[test]
fn class_spec_new_is_exact() {
  let spec = ClassSpec::new(4096, 2);
  assert_eq!((spec.slot_size(), spec.slots()), (4096, 2));
  assert_ne!(spec, ClassSpec::at_least(4096, 2));
}

#[test]
fn class_spec_at_least_keeps_its_minimum() {
  let spec = ClassSpec::at_least(18_437, 3);
  assert_eq!((spec.slot_size(), spec.slots()), (18_437, 3));
}

#[test]
fn size_class_and_slot_id_expose_their_numbers() {
  assert_eq!(SizeClass::new(5).map(SizeClass::index), Some(5));
  assert_eq!(SizeClass::new(7).map(SizeClass::index), Some(7));
  assert_eq!(SizeClass::new(8), None);
  assert_eq!(format!("{:?}", SizeClass::new(3).unwrap()), "SizeClass(3)");
  assert_eq!(SlotId::new(7).get(), 7);
}

#[test]
fn heap_fallback_defaults_to_oversize_and_exhausted() {
  assert_eq!(HeapFallback::default(), HeapFallback::OversizeAndExhausted);
}

fn ok(cfg: PoolConfig, page: usize) -> ResolvedConfig {
  cfg.resolve_with_page(page).unwrap()
}

fn err(cfg: PoolConfig) -> BuildError {
  cfg.resolve_with_page(4096).unwrap_err()
}

fn resolves(cfg: PoolConfig) -> bool {
  cfg.resolve_with_page(4096).is_ok()
}

fn exact(slot_size: u32, slots: u16) -> ClassSpec {
  ClassSpec::new(slot_size, slots)
}

/// A configuration of the one class `spec`.
fn one(spec: ClassSpec) -> PoolConfig {
  PoolConfig::new().with_classes(&[spec])
}

#[test]
fn pool_config_new_is_the_default() {
  let cfg = PoolConfig::new();
  assert_eq!(cfg, PoolConfig::default());
  assert_eq!(cfg.classes(), None);
  assert_eq!(cfg.slot_align(), 4096);
  assert!(!cfg.zeroize_on_return());
  assert_eq!(cfg.heap_fallback(), HeapFallback::OversizeAndExhausted);
  assert_eq!(cfg.max_heap_len(), 16 << 20);
  assert_eq!((cfg.prefault(), cfg.lock()), (false, false));
}

#[test]
fn builders_set_what_accessors_read() {
  let cfg = PoolConfig::new()
    .with_slot_align(8192)
    .with_zeroize_on_return(true)
    .with_heap_fallback(HeapFallback::Never)
    .with_max_heap_len(1 << 20)
    .with_prefault(true)
    .with_lock(true)
    .with_classes(&[exact(8192, 4)]);
  assert!(cfg.prefault() && cfg.lock());
  assert!(!cfg.with_prefault(false).prefault());
  assert!(!cfg.with_lock(false).lock());
  assert_eq!(cfg.slot_align(), 8192);
  assert!(cfg.zeroize_on_return());
  assert_eq!(cfg.heap_fallback(), HeapFallback::Never);
  assert_eq!(cfg.max_heap_len(), 1 << 20);
  assert_eq!(cfg.classes(), Some(&[exact(8192, 4)][..]));

  // A second call leaves nothing of the first: no stale class that derived
  // equality or `Debug` would see.
  let (a, b, c) = (exact(4096, 1), exact(8192, 1), exact(16_384, 1));
  let twice = PoolConfig::new()
    .with_classes(&[a, b, c])
    .with_classes(&[a]);
  let once = PoolConfig::new().with_classes(&[a]);
  assert_eq!(twice, once);
  assert_eq!(format!("{twice:?}"), format!("{once:?}"));
}

#[test]
fn with_classes_is_const_and_keeps_at_most_eight() {
  const C: PoolConfig = PoolConfig::new().with_classes(&[ClassSpec::new(4096, 1); 10]);
  assert_eq!(C.classes().unwrap().len(), 8);
  assert_eq!(err(C), BuildError::TooManyClasses(TooManyClasses::new(10)));
  let eight: [ClassSpec; 8] = core::array::from_fn(|k| exact(4096 * (k as u32 + 1), 1));
  assert_eq!(
    ok(PoolConfig::new().with_classes(&eight), 4096).classes(),
    eight
  );
}

#[test]
fn default_set_resolves_to_four_exact_classes() {
  let resolved = ok(PoolConfig::new(), 4096);
  assert_eq!(
    resolved.classes(),
    [
      exact(4096, 256),
      exact(16_384, 256),
      exact(65_536, 64),
      exact(262_144, 16)
    ]
  );
  assert_eq!(
    (resolved.slot_align(), resolved.arena_align()),
    (4096, 4096)
  );
}

#[test]
fn classes_do_not_depend_on_the_page_size() {
  let base = ok(PoolConfig::new(), 4096);
  for page in [4096, 16_384, 65_536] {
    let resolved = ok(PoolConfig::new(), page);
    assert_eq!(resolved.classes(), base.classes(), "page {page}");
    assert_eq!(resolved.arena_align(), page);
    let raised = ok(PoolConfig::new().with_slot_align(65_536), page);
    assert_eq!(raised.arena_align(), 65_536, "page {page}");
  }
}

#[test]
fn a_page_size_that_is_not_a_power_of_two_is_ignored() {
  for page in [0, 3000, usize::MAX] {
    let resolved = ok(PoolConfig::new(), page);
    assert_eq!(
      (resolved.arena_align(), resolved.slot_align()),
      (4096, 4096),
      "page {page}"
    );
  }
}

#[test]
fn raised_alignment_merges_the_default_set() {
  let cases: [(usize, &[ClassSpec]); 3] = [
    (
      16_384,
      &[exact(16_384, 512), exact(65_536, 64), exact(262_144, 16)],
    ),
    (65_536, &[exact(65_536, 576), exact(262_144, 16)]),
    (262_144, &[exact(262_144, 592)]),
  ];
  for (align, want) in cases {
    let resolved = ok(PoolConfig::new().with_slot_align(align), 4096);
    assert_eq!(resolved.classes(), want, "slot alignment {align}");
    let slots: u32 = resolved
      .classes()
      .iter()
      .map(|spec| u32::from(spec.slots()))
      .sum();
    assert_eq!(slots, 592, "slot alignment {align}: no slot is dropped");
  }
}

#[test]
fn slot_align_must_be_a_power_of_two_of_at_least_4096() {
  for align in [0, 2048, 4095, 6144] {
    assert_eq!(
      err(PoolConfig::new().with_slot_align(align)),
      BuildError::SlotAlign(BadAlign::new(align))
    );
  }
  for align in [4096, 8192] {
    assert!(resolves(PoolConfig::new().with_slot_align(align)));
  }
}

#[test]
fn an_exact_zero_is_slot_size() {
  assert_eq!(
    err(one(exact(0, 1))),
    BuildError::SlotSize(ClassFault::new(0, 0, 1))
  );
  assert!(resolves(one(exact(4096, 1))));
}

#[test]
fn at_least_zero_is_one_slot_alignment() {
  let zero = one(ClassSpec::at_least(0, 1));
  assert_eq!(ok(zero, 4096).classes(), [exact(4096, 1)]);
  assert_eq!(
    ok(zero.with_slot_align(8192), 4096).classes(),
    [exact(8192, 1)]
  );
}

#[test]
fn at_least_rounding_past_u32_is_slot_size() {
  assert_eq!(
    err(one(ClassSpec::at_least(u32::MAX, 1))),
    BuildError::SlotSize(ClassFault::new(0, u32::MAX, 1))
  );
  // The largest minimum that rounds within `u32`: a 4 GiB arena, which only
  // a 64-bit `usize` can lay out.
  let top = one(ClassSpec::at_least(0xFFFF_F000, 1));
  #[cfg(target_pointer_width = "64")]
  assert_eq!(ok(top, 4096).classes(), [exact(0xFFFF_F000, 1)]);
  #[cfg(target_pointer_width = "32")]
  assert_eq!(
    err(top),
    BuildError::ArenaTooLarge(ClassFault::new(0, 0xFFFF_F000, 1))
  );
}

#[test]
fn explicit_classes_that_round_to_one_size_fail_class_order() {
  let rounded =
    PoolConfig::new().with_classes(&[ClassSpec::at_least(1, 1), ClassSpec::at_least(4096, 1)]);
  assert_eq!(
    err(rounded),
    BuildError::ClassOrder(ClassFault::new(1, 4096, 1))
  );
  let falling = PoolConfig::new().with_classes(&[exact(8192, 1), exact(4096, 1)]);
  assert_eq!(
    err(falling),
    BuildError::ClassOrder(ClassFault::new(1, 4096, 1))
  );
  assert!(resolves(PoolConfig::new().with_classes(&[
    ClassSpec::at_least(1, 1),
    ClassSpec::at_least(4097, 1)
  ])));
  assert!(resolves(
    PoolConfig::new().with_classes(&[exact(4096, 1), exact(8192, 1)])
  ));
}

#[test]
fn an_exact_size_must_be_a_multiple_of_the_alignment() {
  assert_eq!(
    err(one(exact(5000, 1))),
    BuildError::SlotNotAligned(ClassFault::new(0, 5000, 1))
  );
  assert_eq!(
    err(one(exact(4096, 1)).with_slot_align(8192)),
    BuildError::SlotNotAligned(ClassFault::new(0, 4096, 1))
  );
  assert!(resolves(one(exact(8192, 1))));
  assert!(resolves(one(exact(8192, 1)).with_slot_align(8192)));
}

#[test]
fn slot_counts_outside_1_to_32768_are_refused() {
  assert_eq!(
    err(one(exact(4096, 0))),
    BuildError::SlotCount(ClassFault::new(0, 4096, 0))
  );
  assert_eq!(
    err(one(exact(4096, 32_769))),
    BuildError::SlotCount(ClassFault::new(0, 4096, 32_769))
  );
  assert_eq!(
    ok(one(exact(4096, 32_768)), 4096).classes(),
    [exact(4096, 32_768)]
  );
  assert!(resolves(one(exact(4096, 1))));
}

#[test]
fn an_empty_list_is_no_classes() {
  assert_eq!(
    err(PoolConfig::new().with_classes(&[])),
    BuildError::NoClasses
  );
  assert!(resolves(one(exact(4096, 1))));
}

#[test]
fn the_first_fault_in_list_order_is_reported() {
  let cfg = PoolConfig::new().with_classes(&[exact(4096, 1), exact(0, 1), exact(5000, 0)]);
  assert_eq!(err(cfg), BuildError::SlotSize(ClassFault::new(1, 0, 1)));
  // Within a class, the size is checked before the count.
  assert_eq!(
    err(one(exact(0, 0))),
    BuildError::SlotSize(ClassFault::new(0, 0, 0))
  );
  assert!(resolves(PoolConfig::new().with_classes(&[
    exact(4096, 1),
    exact(8192, 1),
    exact(12_288, 1)
  ])));
}

#[cfg(target_pointer_width = "32")]
#[test]
fn arena_too_large_on_32_bit() {
  assert_eq!(
    err(one(exact(1 << 20, 4096))),
    BuildError::ArenaTooLarge(ClassFault::new(0, 1 << 20, 4096))
  );
  assert!(resolves(one(exact(1 << 20, 1024))));
}

#[test]
fn resolved_config_carries_the_settings() {
  let cfg = PoolConfig::new()
    .with_zeroize_on_return(true)
    .with_heap_fallback(HeapFallback::Oversize)
    .with_max_heap_len(12_345);
  let resolved = ok(cfg, 4096);
  assert!(resolved.zeroize_on_return());
  assert_eq!(resolved.heap_fallback(), HeapFallback::Oversize);
  assert_eq!(resolved.max_heap_len(), 12_345);
  assert_eq!((resolved.prefault(), resolved.lock()), (false, false));
  let resolved = ok(cfg.with_prefault(true), 4096);
  assert_eq!((resolved.prefault(), resolved.lock()), (true, false));
  let resolved = ok(cfg.with_lock(true), 4096);
  assert_eq!((resolved.prefault(), resolved.lock()), (false, true));
}

#[test]
fn configs_are_copy_send_sync() {
  fn copy_send_sync<T: Copy + Send + Sync>() {}
  copy_send_sync::<PoolConfig>();
  copy_send_sync::<ResolvedConfig>();
}

#[test]
fn resolve_uses_the_host_page_only_for_the_arena_alignment() {
  let resolved = PoolConfig::new().resolve().unwrap();
  assert_eq!(resolved.classes(), ok(PoolConfig::new(), 4096).classes());
  assert!(resolved.arena_align().is_power_of_two());
  assert!(resolved.arena_align() >= 4096);
}
