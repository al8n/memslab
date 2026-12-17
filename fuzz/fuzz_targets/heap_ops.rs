//! `HeapBufPool` and `HeapLease` against a model, over scripts libFuzzer
//! writes.
//!
//! Byte 0's bit 0 turns the wipe on, for a pool whose limit on one allocation
//! is 32 KiB: below the largest argument, so a checkout or a relocation can be
//! refused. Every 3 bytes after it are one operation, `[opcode, arg_lo,
//! arg_hi]` with `arg = u16::from_le_bytes([arg_lo, arg_hi])`, applied to the
//! most recent of at most 8 live leases:
//!
//! | `opcode % 13` | Operation |
//! |---|---|
//! | 0 | `checkout(arg)`, which pushes a lease |
//! | 1 | `extend_from_slice` of `arg` bytes |
//! | 2 | `min(arg, spare_len)` bytes written into the spare, then `commit` |
//! | 3 | `fill_with`, returning a prefix of `min(arg, spare_len)` bytes |
//! | 4 | `fill_with`, returning a detached `&mut []` |
//! | 5 | `fill_with`, returning an error |
//! | 6 | `consume(arg)` |
//! | 7 | `compact()` |
//! | 8 | `clear()` |
//! | 9 | `relocate(arg)` |
//! | 10 | `into_vec()`, compared with the model; the lease is gone |
//! | 11 | a drop of the lease |
//! | 12 | a read of the data through `data_mut()` |
//!
//! After each operation, the harness first folds every byte of the top
//! lease's `data()` through `black_box`, so a read past the buffer reaches
//! AddressSanitizer, and only then compares the window with the model.
//!
//! The over-read canary's seed is `00 00 00 01 01 00 01`: no wipe,
//! `checkout(256)`, then an extend of 256 bytes, which fills the window.
#![no_main]

use std::{collections::VecDeque, hint::black_box, mem::MaybeUninit};

use libfuzzer_sys::fuzz_target;
use memslab::{CheckoutError, FillError, HeapBufPool, HeapLease, LeaseError, MIN_POOLED_LEN};

/// The pool's limit on one allocation.
const MAX_LEN: u32 = 32_768;

/// The same limit, as a length.
const LIMIT: usize = MAX_LEN as usize;

/// The most leases live at once.
const MAX_LIVE: usize = 8;

/// A live lease, and its window as the model sees it.
struct Live {
  lease: HeapLease,
  data: VecDeque<u8>,
  head: usize,
  cap: usize,
}

impl Live {
  fn spare_len(&self) -> usize {
    self.cap - self.head - self.data.len()
  }
}

fn no_space(refused: LeaseError) -> Option<(usize, usize)> {
  match refused {
    LeaseError::NoSpace(payload) => Some((payload.requested(), payload.available())),
    _ => None,
  }
}

fn underflow(refused: LeaseError) -> Option<(usize, usize)> {
  match refused {
    LeaseError::Underflow(payload) => Some((payload.requested(), payload.available())),
    _ => None,
  }
}

fn oversize(refused: CheckoutError) -> Option<(usize, usize)> {
  match refused {
    CheckoutError::Oversize(payload) => Some((payload.requested(), payload.limit())),
    _ => None,
  }
}

/// `len` bytes of a pattern that `salt` varies.
fn pattern(len: usize, salt: u8) -> Vec<u8> {
  (0..len).map(|i| (i as u8) ^ salt).collect()
}

fn checkout(pool: &HeapBufPool, min_len: usize, live: &mut Vec<Live>) {
  if live.len() == MAX_LIVE {
    return;
  }
  match pool.checkout(min_len) {
    Ok(lease) => {
      assert!(
        min_len <= LIMIT,
        "checkout({min_len}) above the limit succeeded"
      );
      let cap = lease.capacity();
      assert!(cap >= min_len.max(MIN_POOLED_LEN).min(LIMIT));
      live.push(Live {
        lease,
        data: VecDeque::new(),
        head: 0,
        cap,
      });
    }
    Err(refused) => {
      assert!(
        min_len > LIMIT,
        "checkout({min_len}) within the limit was refused"
      );
      assert_eq!(oversize(refused), Some((min_len, LIMIT)));
    }
  }
}

fn relocate(mut top: Live, min_len: usize) -> Live {
  let needed = min_len.max(top.data.len());
  match top.lease.relocate(min_len) {
    Ok(moved) => {
      assert!(
        needed <= LIMIT,
        "relocate({min_len}) above the limit succeeded"
      );
      if needed <= top.cap {
        assert_eq!(moved.capacity(), top.cap);
      } else {
        assert!(moved.capacity() >= needed);
        top.cap = moved.capacity();
      }
      top.lease = moved;
      top.head = 0;
    }
    Err(refused) => {
      assert!(
        needed > LIMIT,
        "relocate({min_len}) within the limit was refused"
      );
      assert_eq!(oversize(refused.error()), Some((needed, LIMIT)));
      top.lease = refused.into_lease();
    }
  }
  top
}

/// Applies one window operation, 1 to 8 or 12, to the top lease and its model.
fn step(top: &mut Live, opcode: u8, arg: usize) {
  let spare_len = top.spare_len();
  match opcode {
    1 => {
      let bytes = pattern(arg, 0x00);
      let extended = top.lease.extend_from_slice(&bytes);
      if arg <= spare_len {
        assert_eq!(extended, Ok(()));
        top.data.extend(bytes);
      } else {
        assert_eq!(extended.map_err(no_space), Err(Some((arg, spare_len))));
      }
    }
    2 => {
      let bytes = pattern(arg.min(spare_len), 0x5C);
      for (slot, byte) in top.lease.spare_mut().iter_mut().zip(&bytes) {
        *slot = MaybeUninit::new(*byte);
      }
      // SAFETY: the loop above initialized the first `bytes.len()` bytes of
      // the spare, which holds at least that many.
      let committed = unsafe { top.lease.commit(bytes.len()) };
      assert_eq!(committed, Ok(()));
      top.data.extend(bytes);
    }
    3 => {
      let bytes = pattern(arg.min(spare_len), 0xA3);
      let filled = top
        .lease
        .fill_with(|spare| Ok::<_, ()>(spare[..bytes.len()].write_copy_of_slice(&bytes)));
      assert_eq!(filled, Ok(bytes.len()));
      top.data.extend(bytes);
    }
    4 => {
      let filled = top.lease.fill_with(|_| Ok::<_, ()>(&mut [][..]));
      assert_eq!(filled, Err(FillError::Detached));
    }
    5 => {
      let filled = top.lease.fill_with(|spare| {
        if let Some(first) = spare.first_mut() {
          *first = MaybeUninit::new(0xEE);
        }
        Err::<&mut [u8], _>("refused")
      });
      assert_eq!(filled, Err(FillError::Inner("refused")));
    }
    6 => {
      let len = top.data.len();
      let consumed = top.lease.consume(arg);
      if arg <= len {
        assert_eq!(consumed, Ok(()));
        top.data.drain(..arg);
        top.head += arg;
        if top.data.is_empty() {
          top.head = 0;
        }
      } else {
        assert_eq!(consumed.map_err(underflow), Err(Some((arg, len))));
      }
    }
    7 => {
      top.lease.compact();
      top.head = 0;
    }
    8 => {
      top.lease.clear();
      top.data.clear();
      top.head = 0;
    }
    12 => {
      let data = top.lease.data_mut();
      assert!(
        data.iter().eq(top.data.iter()),
        "data_mut differs from the model"
      );
    }
    _ => unreachable!("opcode {opcode} is not a window operation"),
  }
}

/// Folds every byte of the top lease's data through `black_box`, then
/// compares the window with the model.
fn check(top: &Live) {
  let data = top.lease.data();
  black_box(data.iter().fold(0_u8, |acc, &byte| acc ^ black_box(byte)));
  assert!(
    data.iter().eq(top.data.iter()),
    "the data differs from the model"
  );
  assert_eq!(top.lease.len(), top.data.len());
  assert_eq!(top.lease.capacity(), top.cap);
  assert_eq!(top.lease.spare_len(), top.spare_len());
}

fuzz_target!(|input: &[u8]| {
  let Some((&flags, script)) = input.split_first() else {
    return;
  };
  let pool = HeapBufPool::new()
    .with_zeroize_on_return(flags & 1 == 1)
    .with_max_len(MAX_LEN);
  let mut live: Vec<Live> = Vec::new();
  for op in script.chunks_exact(3) {
    let arg = usize::from(u16::from_le_bytes([op[1], op[2]]));
    match op[0] % 13 {
      0 => checkout(&pool, arg, &mut live),
      9 => {
        if let Some(top) = live.pop() {
          live.push(relocate(top, arg));
        }
      }
      10 => {
        if let Some(top) = live.pop() {
          let expected: Vec<u8> = top.data.iter().copied().collect();
          assert_eq!(top.lease.into_vec(), expected);
        }
      }
      11 => {
        live.pop();
      }
      opcode => {
        if let Some(top) = live.last_mut() {
          step(top, opcode, arg);
        }
      }
    }
    if let Some(top) = live.last() {
      check(top);
    }
  }
});
