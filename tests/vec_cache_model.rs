//! Property tests for [`LocalVecCache`] and [`InFlightVec`] against
//! [`vec_cache_model::VecCacheModel`].
#![cfg(any(feature = "std", feature = "alloc"))]

#[path = "support/vec_cache_model.rs"]
mod vec_cache_model;

use memslab::VecCacheConfig;
use proptest::prelude::*;
use vec_cache_model::{VecCacheModel, VecCacheOp};

fn op_strategy() -> impl Strategy<Value = VecCacheOp> {
  prop_oneof![
    4 => Just(VecCacheOp::Take),
    3 => (any::<usize>(), 0_usize..=512, any::<u8>()).prop_map(|(index, len, byte)| VecCacheOp::WriteSpare { index, len, byte }),
    1 => (any::<usize>(), 1_usize..=512).prop_map(|(index, extra)| VecCacheOp::Grow { index, extra }),
    1 => any::<usize>().prop_map(|index| VecCacheOp::ShrinkToFit { index }),
    2 => any::<usize>().prop_map(|index| VecCacheOp::Hold { index }),
    2 => any::<usize>().prop_map(|index| VecCacheOp::Complete { index }),
    3 => any::<usize>().prop_map(|index| VecCacheOp::Recycle { index }),
    2 => (0_usize..=1024, 0_usize..=128, any::<u8>()).prop_map(|(capacity, len, byte)| VecCacheOp::RecycleForeign { capacity, len, byte }),
  ]
}

proptest! {
  #[test]
  fn vec_cache_matches_model(
    count in 1_usize..=6,
    capacity in prop_oneof![Just(1_usize), Just(64_usize), Just(256_usize)],
    double_cap in any::<bool>(),
    zeroize in any::<bool>(),
    ops in prop::collection::vec(op_strategy(), 1..=40),
  ) {
    let max_cap = if double_cap { capacity * 2 } else { capacity };
    let cfg = VecCacheConfig::new(count, capacity)
      .with_max_capacity(max_cap)
      .with_zeroize_on_return(zeroize);
    let mut model = VecCacheModel::new(cfg);
    for (step, op) in ops.iter().enumerate() {
      model
        .apply(op)
        .map_err(|why| TestCaseError::fail(format!("step {step}: {why}")))?;
    }
    model.finish().map_err(TestCaseError::fail)?;
  }
}
