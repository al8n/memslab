//! [`ScratchSlab`] against the model of `tests/support/scratch_model.rs`,
//! over scripts libFuzzer writes.
//!
//! Byte 0's bit 0 turns the wipe on, and `(byte0 >> 1) % 3` selects the slab
//! length from `{0, 64, 4096}`. Every 3 bytes after it are one operation,
//! `[opcode, arg_lo, arg_hi]` with `arg = u16::from_le_bytes([arg_lo, arg_hi])`:
//!
//! | `opcode % 6` | Operation |
//! |---|---|
//! | 0 | `scope()` with 1..=4 takes |
//! | 1 | `get_mut()` with writes |
//! | 2 | `try_borrow()`, 1..=2 inner scopes, optional `Deref` read and busy check |
//! | 3 | `try_borrow()` with inner scopes, `DerefMut` writes and a scope after them |
//! | 4 | `with_wipe(arg & 1 == 1)` |
//! | 5 | `try_borrow()` with `DerefMut` write and `mem::forget(guard)` |
#![no_main]

#[path = "../../tests/support/scratch_model.rs"]
mod scratch_model;

use libfuzzer_sys::fuzz_target;
use scratch_model::{ScratchModel, ScratchOp};

fn takes_from(opcode: u8, op1: u8, op2: u8, arg: usize, len: usize) -> Vec<(usize, u8)> {
  let bound = len.saturating_add(4).max(1);
  let count = usize::from((opcode >> 4) % 4) + 1;
  let seeds = [arg % bound, usize::from(op1), usize::from(op2), 0];
  let fills = [op1, op2, op1 ^ 0x5A, op2 ^ 0xA5];
  (0..count).map(|i| (seeds[i], fills[i])).collect()
}

fuzz_target!(|input: &[u8]| {
  let Some((&flags, script)) = input.split_first() else {
    return;
  };
  let wipe = flags & 1 == 1;
  let len = match (flags >> 1) % 3 {
    0 => 0,
    1 => 64,
    _ => 4096,
  };
  let mut model = ScratchModel::new(len, wipe);
  for op in script.chunks_exact(3) {
    let arg = usize::from(u16::from_le_bytes([op[1], op[2]]));
    let step = match op[0] % 6 {
      0 => ScratchOp::Scope(takes_from(op[0], op[1], op[2], arg, len)),
      1 => ScratchOp::GetMut(vec![(arg, op[1]), (usize::from(op[2]), op[1] ^ 0x33)]),
      2 => ScratchOp::Guard {
        scopes: vec![
          takes_from(op[0], op[1], op[2], arg, len),
          takes_from(op[0].rotate_right(1), op[2], op[1], arg, len),
        ],
        read_deref: (op[0] & 8) != 0,
        writes: Vec::new(),
        scope_after: Vec::new(),
        try_busy: (op[1] & 1) == 1,
        forget: false,
      },
      3 => ScratchOp::Guard {
        scopes: vec![takes_from(op[0], op[1], op[2], arg, len)],
        read_deref: true,
        writes: vec![(arg, op[2])],
        scope_after: takes_from(op[0].rotate_right(2), op[2], op[1], arg, len),
        try_busy: false,
        forget: false,
      },
      4 => ScratchOp::WithWipe(arg & 1 == 1),
      _ => ScratchOp::Guard {
        scopes: Vec::new(),
        read_deref: false,
        writes: vec![(arg, op[1])],
        scope_after: Vec::new(),
        try_busy: true,
        forget: true,
      },
    };
    model.apply(&step).expect("scratch model agrees");
  }
  model.finish().expect("scratch model agrees at finish");
});
