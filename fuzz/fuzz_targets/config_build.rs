//! `PoolConfig::resolve` against the model of
//! `tests/support/resolve_model.rs`, and `LocalSlabPool::from_resolved` over
//! what resolves, for configurations libFuzzer writes.
//!
//! - Byte 0: the list length, `b % 12`: 0 to 10 classes, or 11 for no list,
//!   the default set.
//! - Byte 1: the slot alignment: `1 << (b % 64)` when `b < 64`, and
//!   `usize::from(b) * 1000` otherwise.
//! - Byte 2: bit 0 turns the wipe on; bits 1 and 2 pick the fallback.
//! - Byte 3: `max_heap_len`, as `u32::from(b) << 12`.
//! - Then 7 bytes per class: the kind (bit 0 set: `at_least`), the slot size
//!   as a `u32` LE, and the slot count as a `u16` LE.
//!
//! `resolve()` must equal the model: the classes, or the refusal and its
//! payload. A configuration that resolves has the footprint of its arenas, each
//! rounded up to the arena alignment, and of two bytes for each slot, and what
//! every pool takes besides. If its arenas total at most 64 MiB, it is built,
//! which must succeed. Each class then serves a checkout of its own capacity, and
//! `class_for` of its slot size names it. The 64 MiB bound keeps every build
//! under libFuzzer's malloc limit, by default its 2048 MB RSS limit, which
//! would report a larger arena as a crash.
#![no_main]

#[path = "../../tests/support/resolve_model.rs"]
mod resolve_model;

use libfuzzer_sys::fuzz_target;
use memslab::{
  BuildError, ClassFault, ClassSpec, HeapFallback, LocalSlabPool, PoolConfig, ResolvedConfig,
};
use resolve_model::{Refusal, expect_resolve};

/// The most arena bytes a configuration may total for the target to build it.
const MAX_ARENA_BYTES: u128 = 64 << 20;

/// A refusal, in the model's terms.
fn refusal(refused: BuildError) -> Refusal {
  let fault = |name, fault: ClassFault| {
    (
      name,
      fault.position(),
      u64::from(fault.slot_size()),
      u32::from(fault.slots()),
    )
  };
  match refused {
    BuildError::NoClasses => ("NoClasses", 0, 0, 0),
    BuildError::TooManyClasses(payload) => ("TooManyClasses", payload.given(), 0, 0),
    BuildError::SlotAlign(payload) => ("SlotAlign", payload.align(), 0, 0),
    BuildError::SlotSize(payload) => fault("SlotSize", payload),
    BuildError::SlotNotAligned(payload) => fault("SlotNotAligned", payload),
    BuildError::SlotCount(payload) => fault("SlotCount", payload),
    BuildError::ClassOrder(payload) => fault("ClassOrder", payload),
    BuildError::ArenaTooLarge(payload) => fault("ArenaTooLarge", payload),
    other => panic!("a refusal resolve never makes: {other}"),
  }
}

/// The bytes of the arenas of `resolved`, and of what goes with their slots: for each
/// its place in a free stack, two bytes, and the count of its readers, four.
fn arenas_and_places(resolved: &ResolvedConfig) -> (u128, u128) {
  let align = resolved.arena_align() as u128;
  resolved
    .classes()
    .iter()
    .fold((0, 0), |(arenas, places), spec| {
      let slots = u128::from(spec.slots());
      let arena = (u128::from(spec.slot_size()) * slots).div_ceil(align) * align;
      (arenas + arena, places + slots * (2 + 4))
    })
}

fuzz_target!(|bytes: &[u8]| {
  let [length, align, flags, heap, classes @ ..] = bytes else {
    return;
  };
  let slot_align = if *align < 64 {
    1_usize.checked_shl(u32::from(*align % 64)).unwrap_or(0)
  } else {
    usize::from(*align) * 1000
  };
  let fallback = match (flags >> 1) & 3 {
    0 => HeapFallback::Never,
    1 => HeapFallback::Oversize,
    _ => HeapFallback::OversizeAndExhausted,
  };
  let list: Option<Vec<(bool, u32, u16)>> = match length % 12 {
    11 => None,
    n => Some(
      classes
        .chunks_exact(7)
        .take(usize::from(n))
        .map(|class| {
          (
            class[0] & 1 != 0,
            u32::from_le_bytes([class[1], class[2], class[3], class[4]]),
            u16::from_le_bytes([class[5], class[6]]),
          )
        })
        .collect(),
    ),
  };

  let mut config = PoolConfig::new()
    .with_slot_align(slot_align)
    .with_zeroize_on_return(flags & 1 != 0)
    .with_heap_fallback(fallback)
    .with_max_heap_len(u32::from(*heap) << 12);
  if let Some(list) = &list {
    let specs: Vec<ClassSpec> = list
      .iter()
      .map(|&(at_least, size, slots)| {
        if at_least {
          ClassSpec::at_least(size, slots)
        } else {
          ClassSpec::new(size, slots)
        }
      })
      .collect();
    config = config.with_classes(&specs);
  }

  // `max(host page, 4096)`: the default configuration's arena alignment.
  let default = PoolConfig::new().resolve().expect("the default resolves");
  let page = default.arena_align();
  let given = list.as_ref().map_or(0, Vec::len);
  let expected = expect_resolve(list.as_deref(), given, slot_align, page);
  let resolved = config.resolve();
  let got = resolved
    .as_ref()
    .map(|resolved| {
      resolved
        .classes()
        .iter()
        .map(|spec| (spec.slot_size(), spec.slots()))
        .collect::<Vec<_>>()
    })
    .map_err(|refused| refusal(*refused));
  assert_eq!(got, expected);

  let Ok(resolved) = resolved else {
    return;
  };
  let (total, places) = arenas_and_places(&resolved);
  let (default_total, default_places) = arenas_and_places(&default);
  assert_eq!(
    resolved.footprint() as u128 - total - places,
    default.footprint() as u128 - default_total - default_places,
    "what a pool takes besides does not depend on its configuration"
  );
  if total > MAX_ARENA_BYTES {
    return;
  }
  let pool =
    LocalSlabPool::from_resolved(&resolved).expect("a resolved configuration within 64 MiB builds");
  let mut leases = Vec::new();
  for (class, spec) in pool.classes() {
    let lease = pool
      .checkout_class(class)
      .expect("a fresh class has a free slot");
    assert_eq!(lease.capacity(), spec.slot_size() as usize);
    assert_eq!(pool.class_for(spec.slot_size() as usize), Some(class));
    leases.push(lease);
  }
  drop(leases);
});
