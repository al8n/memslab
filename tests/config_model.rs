//! `PoolConfig::resolve` against the model of `support/resolve_model.rs`,
//! over arbitrary configurations. An expected value comes only from the
//! model, never from `resolve`.

#[path = "support/resolve_model.rs"]
mod resolve_model;

use memslab::{BuildError, ClassSpec, PoolConfig};
use proptest::prelude::*;
use resolve_model::{Refusal, expect_resolve};

/// A refusal, in the model's terms.
fn refusal(refused: BuildError) -> Refusal {
  let fault = |name, fault: memslab::ClassFault| {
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

/// A slot size: anything, or a small multiple of 4096, which resolves.
fn size() -> impl Strategy<Value = u32> {
  prop_oneof![any::<u32>(), (0_u32..=64).prop_map(|k| k * 4096)]
}

/// A class, as `(at_least, size, slots)`.
fn class() -> impl Strategy<Value = (bool, u32, u16)> {
  (any::<bool>(), size(), 0_u16..=40_000)
}

/// An explicit list of 0 to 10 classes, or, one time in eight, the default.
fn list() -> impl Strategy<Value = Option<Vec<(bool, u32, u16)>>> {
  prop_oneof![
    1 => Just(None),
    7 => prop::collection::vec(class(), 0..=10).prop_map(Some),
  ]
}

/// A slot alignment: a power of two up to `1 << 40`, or anything. A shift a
/// `usize` cannot hold gives 0.
fn slot_align() -> impl Strategy<Value = usize> {
  prop_oneof![
    (0_u32..=40).prop_map(|k| 1_usize.checked_shl(k).unwrap_or(0)),
    any::<usize>(),
  ]
}

proptest! {
  #[test]
  fn resolve_matches_the_model(list in list(), slot_align in slot_align()) {
    // `max(host page, 4096)`: the default configuration's arena alignment.
    let page = PoolConfig::new().resolve().expect("the default resolves").arena_align();
    let mut config = PoolConfig::new().with_slot_align(slot_align);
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
    let given = list.as_ref().map_or(0, Vec::len);
    let expected = expect_resolve(list.as_deref(), given, slot_align, page);
    let resolved = config
      .resolve()
      .map(|resolved| {
        resolved
          .classes()
          .iter()
          .map(|spec| (spec.slot_size(), spec.slots()))
          .collect::<Vec<_>>()
      })
      .map_err(refusal);
    prop_assert_eq!(resolved, expected);
  }
}
