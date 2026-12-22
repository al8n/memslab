//! Property tests for [`ScratchSlab`] against [`scratch_model::ScratchModel`].
#![cfg(any(feature = "std", feature = "alloc"))]

#[path = "support/scratch_model.rs"]
mod scratch_model;

use proptest::prelude::*;
use scratch_model::{ScratchModel, ScratchOp};

fn take_list(max_len: usize) -> impl Strategy<Value = Vec<(usize, u8)>> {
  prop::collection::vec((0_usize..=max_len + 8, any::<u8>()), 0..=6)
}

fn write_list(max_len: usize) -> impl Strategy<Value = Vec<(usize, u8)>> {
  prop::collection::vec((0_usize..=max_len.max(1) * 2, any::<u8>()), 0..=4)
}

fn op_strategy(max_len: usize) -> impl Strategy<Value = ScratchOp> {
  prop_oneof![
    4 => take_list(max_len).prop_map(ScratchOp::Scope),
    3 => write_list(max_len).prop_map(ScratchOp::GetMut),
    4 => (
      prop::collection::vec(take_list(max_len), 0..=3),
      any::<bool>(),
      write_list(max_len),
      take_list(max_len),
      any::<bool>(),
      prop::bool::weighted(0.05),
    )
      .prop_map(
        |(scopes, read_deref, writes, scope_after, try_busy, forget)| ScratchOp::Guard {
          scopes,
          read_deref,
          writes,
          scope_after,
          try_busy,
          forget,
        }
      ),
    1 => any::<bool>().prop_map(ScratchOp::WithWipe),
  ]
}

fn run_script(len: usize, wipe: bool, ops: Vec<ScratchOp>) -> Result<(), TestCaseError> {
  let mut model = ScratchModel::new(len, wipe);
  for (step, op) in ops.iter().enumerate() {
    model
      .apply(op)
      .map_err(|why| TestCaseError::fail(format!("step {step}: {why}")))?;
  }
  model.finish().map_err(TestCaseError::fail)
}

proptest! {
  #[test]
  fn scratch_matches_model(
    len in prop_oneof![Just(0_usize), Just(1_usize), Just(64_usize), Just(256_usize)],
    wipe in any::<bool>(),
    ops in prop::collection::vec(op_strategy(256), 1..=30),
  ) {
    run_script(len, wipe, ops)?;
  }

  #[test]
  fn scratch_with_wipe_on_from_start_always_opens_on_zeros(
    len in prop_oneof![Just(0_usize), Just(64_usize), Just(256_usize)],
    ops in prop::collection::vec(
      prop_oneof![
        4 => take_list(256).prop_map(ScratchOp::Scope),
        3 => write_list(256).prop_map(ScratchOp::GetMut),
        4 => (
          prop::collection::vec(take_list(256), 0..=3),
          any::<bool>(),
          write_list(256),
          take_list(256),
          any::<bool>(),
          prop::bool::weighted(0.1),
        )
          .prop_map(
            |(scopes, read_deref, writes, scope_after, try_busy, forget)| ScratchOp::Guard {
              scopes,
              read_deref,
              writes,
              scope_after,
              try_busy,
              forget,
            }
          ),
      ],
      1..=30,
    ),
  ) {
    run_script(len, true, ops)?;
  }
}
