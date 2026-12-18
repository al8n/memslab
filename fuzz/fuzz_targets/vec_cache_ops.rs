//! [`LocalVecCache`] and [`InFlightVec`] against the model of
//! `tests/support/vec_cache_model.rs`, over scripts libFuzzer writes.
//!
//! Byte 0 sets the config:
//! - `(flags & 0b111) + 1`: `count` in `1..=8`;
//! - `(flags >> 3) % 3`: `capacity` from `{1, 64, 4096}`;
//! - `(flags >> 5) & 1`: cap multiplier (`1` or `2`);
//! - `(flags >> 6) & 1`: `zeroize_on_return`.
//!
//! Every 3 bytes after it are one operation, `[opcode, arg_lo, arg_hi]` with
//! `arg = u16::from_le_bytes([arg_lo, arg_hi])`:
//!
//! | `opcode % 8` | Operation |
//! |---|---|
//! | 0 | `take()` |
//! | 1 | write `arg % (2 * cap)` bytes within spare |
//! | 2 | grow a live `Vec` by `(arg % 512) + 1` bytes |
//! | 3 | clear and `shrink_to_fit()` a live `Vec` |
//! | 4 | wrap a live `Vec` in `InFlightVec` |
//! | 5 | complete an `InFlightVec` |
//! | 6 | recycle a live `Vec` |
//! | 7 | build and recycle a foreign `Vec` of capacity `arg % (3 * cap)` |
//!
//! Every held `InFlightVec` is completed before the input ends.
#![no_main]

#[path = "../../tests/support/vec_cache_model.rs"]
mod vec_cache_model;

use libfuzzer_sys::fuzz_target;
use memslab::VecCacheConfig;
use vec_cache_model::{VecCacheModel, VecCacheOp};

fuzz_target!(|input: &[u8]| {
  let Some((&flags, script)) = input.split_first() else {
    return;
  };
  let count = usize::from((flags & 0b111) + 1);
  let capacity = match (flags >> 3) % 3 {
    0 => 1,
    1 => 64,
    _ => 4096,
  };
  let max_capacity = if ((flags >> 5) & 1) == 1 {
    capacity * 2
  } else {
    capacity
  };
  let zeroize = ((flags >> 6) & 1) == 1;
  let cfg = VecCacheConfig::new(count, capacity)
    .with_max_capacity(max_capacity)
    .with_zeroize_on_return(zeroize);

  let mut model = VecCacheModel::new(cfg);
  for op in script.chunks_exact(3) {
    let arg = usize::from(u16::from_le_bytes([op[1], op[2]]));
    let idx = usize::from(op[0] >> 3);
    let step = match op[0] % 8 {
      0 => VecCacheOp::Take,
      1 => VecCacheOp::WriteSpare {
        index: idx,
        len: arg % (capacity * 2 + 1),
        byte: op[1],
      },
      2 => VecCacheOp::Grow {
        index: idx,
        extra: (arg % 512) + 1,
      },
      3 => VecCacheOp::ShrinkToFit { index: idx },
      4 => VecCacheOp::Hold { index: idx },
      5 => VecCacheOp::Complete { index: idx },
      6 => VecCacheOp::Recycle { index: idx },
      _ => VecCacheOp::RecycleForeign {
        capacity: arg % (capacity * 3 + 1),
        len: usize::from(op[2]),
        byte: op[1],
      },
    };
    model.apply(&step).expect("vec_cache model agrees");
  }
  model.finish().expect("vec_cache model agrees at finish");
});
