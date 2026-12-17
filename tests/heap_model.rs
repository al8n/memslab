//! `HeapLease` against a reference model, over scripts of window operations.
//!
//! The harness drives a lease through the `BufPool` and `BufLease` traits, so
//! it can drive any pool of this crate. The model tracks the window's `head`
//! and `cap` and its data. After every operation the harness checks the
//! lease's data, `len`, `is_empty`, `spare_len` and `capacity` exactly against
//! it, and the lengths of `data_mut` and `spare_mut`. A refused operation must
//! return the refusal the model predicts, payload included, and leave all of
//! them as they were.
#![cfg(any(feature = "std", feature = "alloc"))]

use std::{collections::VecDeque, mem::MaybeUninit};

use memslab::{
  BufLease, BufPool, CheckoutError, FillError, HeapBufPool, HeapLease, LeaseError, MIN_POOLED_LEN,
};
use proptest::prelude::*;

/// The pool's limit on one allocation, as `with_max_len` takes it.
const MAX_LEN: u32 = 65_536;

/// One step of a script.
#[derive(Clone, Debug)]
enum Op {
  /// `extend_from_slice` of `len` bytes, counting up from `seed`.
  Extend { len: usize, seed: u8 },
  /// Writes `n` bytes into the spare, then `commit(n)`. An `n` beyond the
  /// spare writes nothing, and the commit must be refused.
  Commit { n: usize, seed: u8 },
  /// `fill_with`, whose closure writes and returns a prefix of `n` bytes, or
  /// fails with `Short` when the spare is shorter than that.
  FillPrefix { n: usize, seed: u8 },
  /// `fill_with`, whose closure writes a byte and returns the empty slice
  /// just past it, which starts one byte into the spare. With an empty spare
  /// it returns the spare itself.
  FillDetached,
  /// `fill_with`, whose closure writes into the spare and then fails.
  FillErr,
  /// `consume(n)`.
  Consume(usize),
  /// `compact()`.
  Compact,
  /// `clear()`.
  Clear,
  /// `relocate(min_len)`.
  Relocate(usize),
  /// Adds `delta` to every byte of the data, through `data_mut`.
  Overwrite(u8),
}

/// Why a `fill_with` closure of this harness fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClosureError {
  /// The spare is shorter than the prefix it was asked for.
  Short,
  /// It failed after writing into the spare.
  Failed,
}

/// The window as the model sees it.
#[derive(Debug)]
struct Model {
  data: VecDeque<u8>,
  head: usize,
  cap: usize,
}

impl Model {
  fn end(&self) -> usize {
    self.head + self.data.len()
  }

  fn spare_len(&self) -> usize {
    self.cap - self.end()
  }
}

/// The hand-over at the end of a script, which `BufLease` does not carry.
trait IntoData: BufLease + Sized {
  fn into_data(self) -> Vec<u8>;
}

impl IntoData for HeapLease {
  fn into_data(self) -> Vec<u8> {
    self.into_vec()
  }
}

fn op() -> impl Strategy<Value = Op> {
  prop_oneof![
    (0_usize..=300, any::<u8>()).prop_map(|(len, seed)| Op::Extend { len, seed }),
    (0_usize..=300, any::<u8>()).prop_map(|(n, seed)| Op::Commit { n, seed }),
    (0_usize..=300, any::<u8>()).prop_map(|(n, seed)| Op::FillPrefix { n, seed }),
    Just(Op::FillDetached),
    Just(Op::FillErr),
    (0_usize..=300).prop_map(Op::Consume),
    Just(Op::Compact),
    Just(Op::Clear),
    (0_usize..=70_000).prop_map(Op::Relocate),
    any::<u8>().prop_map(Op::Overwrite),
  ]
}

/// `len` bytes counting up from `seed`, wrapping.
fn pattern(len: usize, seed: u8) -> Vec<u8> {
  (0..len).map(|i| seed.wrapping_add(i as u8)).collect()
}

/// The least capacity a checkout of `min_len` may have, under `limit`.
fn least_capacity(min_len: usize, limit: usize) -> usize {
  min_len.max(MIN_POOLED_LEN).min(limit)
}

/// `NoSpace`'s payload, as `(requested, available)`.
fn no_space(refused: LeaseError) -> Option<(usize, usize)> {
  match refused {
    LeaseError::NoSpace(payload) => Some((payload.requested(), payload.available())),
    _ => None,
  }
}

/// `Underflow`'s payload, as `(requested, available)`.
fn underflow(refused: LeaseError) -> Option<(usize, usize)> {
  match refused {
    LeaseError::Underflow(payload) => Some((payload.requested(), payload.available())),
    _ => None,
  }
}

/// `Oversize`'s payload, as `(requested, limit)`.
fn oversize(refused: CheckoutError) -> Option<(usize, usize)> {
  match refused {
    CheckoutError::Oversize(payload) => Some((payload.requested(), payload.limit())),
    _ => None,
  }
}

/// The lease's window, exactly as the model has it.
fn check<L: BufLease>(lease: &mut L, model: &Model) -> Result<(), TestCaseError> {
  let data: Vec<u8> = model.data.iter().copied().collect();
  prop_assert_eq!(lease.data(), &data[..]);
  prop_assert_eq!(lease.len(), model.data.len());
  prop_assert_eq!(lease.is_empty(), model.data.is_empty());
  prop_assert_eq!(lease.capacity(), model.cap);
  prop_assert_eq!(lease.spare_len(), model.spare_len());
  prop_assert_eq!(lease.data_mut().len(), model.data.len());
  prop_assert_eq!(lease.spare_mut().len(), model.spare_len());
  Ok(())
}

/// Applies `op` to the lease and to the model, and checks what the lease
/// returned against what the model predicts. Returns the lease, which a
/// relocation may have replaced.
fn step<L: BufLease>(
  mut lease: L,
  model: &mut Model,
  op: &Op,
  limit: usize,
) -> Result<L, TestCaseError> {
  let spare_len = model.spare_len();
  match *op {
    Op::Extend { len, seed } => {
      let bytes = pattern(len, seed);
      let extended = lease.extend_from_slice(&bytes);
      if len <= spare_len {
        prop_assert_eq!(extended, Ok(()));
        model.data.extend(bytes);
      } else {
        prop_assert_eq!(extended.map_err(no_space), Err(Some((len, spare_len))));
      }
    }
    Op::Commit { n, seed } => {
      if n <= spare_len {
        let bytes = pattern(n, seed);
        for (slot, byte) in lease.spare_mut().iter_mut().zip(&bytes) {
          *slot = MaybeUninit::new(*byte);
        }
        // SAFETY: the loop above initialized the first `n` bytes of the
        // spare, which holds at least `n`.
        let committed = unsafe { lease.commit(n) };
        prop_assert_eq!(committed, Ok(()));
        model.data.extend(bytes);
      } else {
        // SAFETY: `n` is beyond the spare, so the commit is refused before it
        // vouches for a byte.
        let committed = unsafe { lease.commit(n) };
        prop_assert_eq!(committed.map_err(no_space), Err(Some((n, spare_len))));
      }
    }
    Op::FillPrefix { n, seed } => {
      let bytes = pattern(n, seed);
      let filled = lease.fill_with(|spare| match spare.get_mut(..n) {
        Some(prefix) => Ok(prefix.write_copy_of_slice(&bytes)),
        None => Err(ClosureError::Short),
      });
      if n <= spare_len {
        prop_assert_eq!(filled, Ok(n));
        model.data.extend(bytes);
      } else {
        prop_assert_eq!(filled, Err(FillError::Inner(ClosureError::Short)));
      }
    }
    Op::FillDetached => {
      let filled = lease.fill_with(|spare| {
        if spare.is_empty() {
          return Ok::<_, ClosureError>(spare.write_copy_of_slice(&[]));
        }
        let written = spare[..1].write_copy_of_slice(&[0xEE]);
        Ok(&mut written[1..])
      });
      if spare_len == 0 {
        prop_assert_eq!(filled, Ok(0));
      } else {
        prop_assert_eq!(filled, Err(FillError::Detached));
      }
    }
    Op::FillErr => {
      let filled = lease.fill_with(|spare| {
        for slot in spare.iter_mut().take(3) {
          *slot = MaybeUninit::new(0xBB);
        }
        Err::<&mut [u8], _>(ClosureError::Failed)
      });
      prop_assert_eq!(filled, Err(FillError::Inner(ClosureError::Failed)));
    }
    Op::Consume(n) => {
      let len = model.data.len();
      let consumed = lease.consume(n);
      if n <= len {
        prop_assert_eq!(consumed, Ok(()));
        model.data.drain(..n);
        model.head += n;
        if model.data.is_empty() {
          model.head = 0;
        }
      } else {
        prop_assert_eq!(consumed.map_err(underflow), Err(Some((n, len))));
      }
    }
    Op::Compact => {
      lease.compact();
      model.head = 0;
    }
    Op::Clear => {
      lease.clear();
      model.data.clear();
      model.head = 0;
    }
    Op::Relocate(min_len) => {
      let needed = min_len.max(model.data.len());
      return match lease.relocate(min_len) {
        Ok(moved) => {
          prop_assert!(
            needed <= limit,
            "relocate({min_len}) above the limit succeeded"
          );
          if needed <= model.cap {
            // It had the room: it compacted, and kept its buffer.
            prop_assert_eq!(moved.capacity(), model.cap);
          } else {
            prop_assert!(moved.capacity() >= needed);
            model.cap = moved.capacity();
          }
          model.head = 0;
          Ok(moved)
        }
        Err(refused) => {
          prop_assert!(
            needed > limit,
            "relocate({min_len}) within the limit was refused"
          );
          prop_assert_eq!(oversize(refused.error()), Some((needed, limit)));
          Ok(refused.into_lease())
        }
      };
    }
    Op::Overwrite(delta) => {
      for byte in lease.data_mut() {
        *byte = byte.wrapping_add(delta);
      }
      for byte in &mut model.data {
        *byte = byte.wrapping_add(delta);
      }
    }
  }
  Ok(lease)
}

/// Checks out `first` bytes from `pool`, runs `ops` against the model, and
/// hands the data over at the end.
fn run<P>(pool: &P, limit: usize, first: usize, ops: &[Op]) -> Result<(), TestCaseError>
where
  P: BufPool,
  P::Lease: IntoData,
{
  let mut lease = match pool.checkout(first) {
    Ok(lease) => lease,
    Err(refused) => return Err(TestCaseError::fail(format!("checkout({first}): {refused}"))),
  };
  prop_assert!(lease.capacity() >= least_capacity(first, limit));
  let mut model = Model {
    data: VecDeque::new(),
    head: 0,
    cap: lease.capacity(),
  };
  check(&mut lease, &model)?;
  for op in ops {
    lease = step(lease, &mut model, op, limit)?;
    check(&mut lease, &model)?;
  }
  let data: Vec<u8> = model.data.iter().copied().collect();
  let handed_over = lease.into_data();
  prop_assert_eq!(&handed_over, &data);
  prop_assert_eq!(handed_over.capacity(), model.cap);
  Ok(())
}

/// A checkout of `min_len` from `pool`, whose limit is `limit`.
fn checkout_case<P: BufPool>(pool: &P, limit: usize, min_len: usize) -> Result<(), TestCaseError> {
  match pool.checkout(min_len) {
    Ok(lease) => {
      prop_assert!(
        min_len <= limit,
        "checkout({min_len}) above the limit succeeded"
      );
      prop_assert!(lease.capacity() >= least_capacity(min_len, limit));
      prop_assert_eq!((lease.len(), lease.spare_len()), (0, lease.capacity()));
    }
    Err(refused) => {
      prop_assert!(
        min_len > limit,
        "checkout({min_len}) within the limit was refused"
      );
      prop_assert_eq!(oversize(refused), Some((min_len, limit)));
    }
  }
  Ok(())
}

proptest! {
  #[test]
  fn heap_lease_matches_the_model(
    zeroize in any::<bool>(),
    first in 0_usize..=1024,
    ops in prop::collection::vec(op(), 1..=64),
  ) {
    let pool = HeapBufPool::new()
      .with_zeroize_on_return(zeroize)
      .with_max_len(MAX_LEN);
    run(&pool, MAX_LEN as usize, first, &ops)?;
  }

  #[test]
  fn checkout_capacity_is_at_least_the_request(min_len in 0_usize..=70_000) {
    let pool = HeapBufPool::new().with_max_len(MAX_LEN);
    checkout_case(&pool, MAX_LEN as usize, min_len)?;
  }
}
