//! The allocation oracle: what `HeapBufPool` and `HeapLease` ask of the
//! allocator, what a wiping lease leaves in the blocks it frees, and how each
//! refuses an allocation that fails.
//!
//! The counting allocator in `support/counting.rs` is this binary's global
//! allocator. Its counters and hooks are per thread, and every test runs on a
//! thread of its own.
#![cfg(any(feature = "std", feature = "alloc"))]

#[path = "support/counting.rs"]
mod counting;

use counting::{Counting, Counts, measure};
use memslab::{CheckoutError, FillError, HeapBufPool, HeapLease};

#[global_allocator]
static A: Counting = Counting;

/// The committed bytes whose fate the probe reads.
const SECRET: &[u8; 12] = b"SECRETSECRET";

/// The three writers that move a lease's `end`.
#[derive(Clone, Copy, Debug)]
enum Writer {
  Extend,
  Commit,
  Fill,
}

const WRITERS: [Writer; 3] = [Writer::Extend, Writer::Commit, Writer::Fill];

/// How the window empties between the two writes of a rewind case.
#[derive(Clone, Copy, Debug)]
enum Rewind {
  Consume,
  Clear,
}

fn wiping() -> HeapBufPool {
  HeapBufPool::new().with_zeroize_on_return(true)
}

/// Appends `bytes` to the data through `writer`.
fn write(lease: &mut HeapLease, writer: Writer, bytes: &[u8]) {
  match writer {
    Writer::Extend => lease.extend_from_slice(bytes).unwrap(),
    Writer::Commit => {
      lease.spare_mut()[..bytes.len()].write_copy_of_slice(bytes);
      // SAFETY: the line above initialized the first `bytes.len()` bytes of
      // the spare.
      unsafe { lease.commit(bytes.len()) }.unwrap();
    }
    Writer::Fill => {
      let filled =
        lease.fill_with(|spare| Ok::<_, ()>(spare[..bytes.len()].write_copy_of_slice(bytes)));
      assert_eq!(filled, Ok(bytes.len()));
    }
  }
}

/// The first 12 bytes of `lease`'s buffer, as the allocator reads them when
/// the lease's drop frees it.
fn freed_prefix(lease: HeapLease) -> [u8; 12] {
  // SAFETY: the lease's drop frees its buffer and nothing else. Every caller
  // committed at least 12 bytes into that buffer, so its first 12 bytes are
  // initialized, and a wipe only overwrites them with zeros.
  unsafe { counting::arm_probe(12) };
  drop(lease);
  let probe = counting::take_probe().unwrap();
  probe[..12].try_into().unwrap()
}

/// `SECRET` written through `writer`, the window emptied by `rewind`, one
/// byte written through `writer` again, and the lease dropped: the first 12
/// bytes of the freed buffer.
fn rewound(zeroize: bool, writer: Writer, rewind: Rewind) -> [u8; 12] {
  let pool = HeapBufPool::new().with_zeroize_on_return(zeroize);
  let mut lease = pool.checkout(0).unwrap();
  write(&mut lease, writer, SECRET);
  match rewind {
    Rewind::Consume => lease.consume(SECRET.len()).unwrap(),
    Rewind::Clear => lease.clear(),
  }
  write(&mut lease, writer, b"x");
  freed_prefix(lease)
}

#[test]
fn heap_cycle_is_one_alloc_one_free() {
  let pool = HeapBufPool::new();
  let ((), counts) = measure(|| drop(pool.checkout(4096).unwrap()));
  assert_eq!(
    counts,
    Counts {
      allocs: 1,
      deallocs: 1,
      reallocs: 0
    }
  );
}

#[test]
fn relocate_with_zeroize_allocates_fresh() {
  let mut lease = wiping().checkout(0).unwrap();
  lease.extend_from_slice(&[7; 100]).unwrap();
  let (moved, counts) = measure(|| lease.relocate(4096).unwrap());
  assert_eq!(
    counts,
    Counts {
      allocs: 1,
      deallocs: 1,
      reallocs: 0
    }
  );
  assert_eq!(moved.data(), &[7; 100]);
}

#[test]
fn relocate_without_zeroize_grows_in_place() {
  let mut lease = HeapBufPool::new().checkout(0).unwrap();
  lease.extend_from_slice(&[7; 100]).unwrap();
  let (moved, counts) = measure(|| lease.relocate(4096).unwrap());
  assert_eq!(
    counts,
    Counts {
      allocs: 0,
      deallocs: 0,
      reallocs: 1
    }
  );
  assert_eq!(moved.data(), &[7; 100]);
}

// A relocation to the capacity it already has needs no allocation, in either
// mode: it only compacts.
#[test]
fn relocate_to_exactly_the_capacity_allocates_nothing() {
  for zeroize in [false, true] {
    let pool = HeapBufPool::new().with_zeroize_on_return(zeroize);
    let mut lease = pool.checkout(0).unwrap();
    lease.extend_from_slice(b"hello").unwrap();
    lease.consume(1).unwrap();
    let capacity = lease.capacity();
    let (moved, counts) = measure(|| lease.relocate(capacity).unwrap());
    assert_eq!(counts, Counts::default(), "zeroize: {zeroize}");
    assert_eq!(
      (moved.data(), moved.capacity()),
      (&b"ello"[..], capacity),
      "zeroize: {zeroize}"
    );
  }
}

#[test]
fn into_vec_allocates_nothing() {
  let mut lease = HeapBufPool::new().checkout(0).unwrap();
  lease.extend_from_slice(b"hello").unwrap();
  let (vec, counts) = measure(|| lease.into_vec());
  assert_eq!(counts, Counts::default());
  assert_eq!(vec, b"hello");
}

// Each writer raises the wipe bound: a writer that left `hwm` alone would
// leave its bytes in the freed buffer.
#[test]
fn drop_wipes_what_each_writer_committed() {
  for writer in WRITERS {
    let mut lease = wiping().checkout(0).unwrap();
    write(&mut lease, writer, SECRET);
    assert_eq!(freed_prefix(lease), [0; 12], "{writer:?}");
  }
}

// The positive control: the probe reads the bytes a lease leaves behind.
#[test]
fn drop_keeps_bytes_without_zeroize() {
  for writer in WRITERS {
    let mut lease = HeapBufPool::new().checkout(0).unwrap();
    write(&mut lease, writer, SECRET);
    assert_eq!(&freed_prefix(lease), SECRET, "{writer:?}");
  }
}

// After a rewind, the second write ends below the first. The wipe bound must
// stay at the first: a writer that set `hwm` to `end` would leave
// `ECRETSECRET` in the freed buffer, as the lease without the wipe shows.
#[test]
fn drop_wipes_the_high_water_mark_across_a_rewind() {
  for writer in WRITERS {
    for rewind in [Rewind::Consume, Rewind::Clear] {
      assert_eq!(
        rewound(true, writer, rewind),
        [0; 12],
        "{writer:?} after {rewind:?}"
      );
      assert_eq!(
        &rewound(false, writer, rewind),
        b"xECRETSECRET",
        "{writer:?} after {rewind:?}"
      );
    }
  }
}

#[test]
fn relocate_with_zeroize_wipes_the_old_buffer() {
  let mut lease = wiping().checkout(0).unwrap();
  lease.extend_from_slice(SECRET).unwrap();
  // SAFETY: the first block the relocation frees is the old buffer, whose
  // first 12 bytes were committed above, and the wipe overwrites them with
  // zeros.
  unsafe { counting::arm_probe(12) };
  let moved = lease.relocate(4096).unwrap();
  assert_eq!(counting::take_probe().unwrap()[..12], [0; 12]);
  assert_eq!(moved.data(), SECRET);
}

// A relocation that only compacts keeps the wipe bound: the bytes the data
// moved off are wiped when the lease drops.
#[test]
fn compacting_relocate_keeps_the_wipe_bound() {
  let mut lease = wiping().checkout(0).unwrap();
  lease.extend_from_slice(SECRET).unwrap();
  lease.consume(6).unwrap();
  let lease = lease.relocate(10).unwrap();
  assert_eq!(lease.data(), b"SECRET");
  assert_eq!(freed_prefix(lease), [0; 12]);
}

#[test]
fn checkout_reports_an_allocation_failure() {
  let pool = HeapBufPool::new();
  counting::fail_next_alloc();
  let (refused, counts) = measure(|| pool.checkout(4096));
  assert_eq!(counts, Counts::default());
  match refused {
    Err(CheckoutError::Alloc(failed)) => assert_eq!(failed.bytes(), 4096),
    other => panic!("wanted an allocation failure, got {other:?}"),
  }
}

// Both modes refuse before they move a byte: the zeroize mode's fresh
// allocation fails, and so does the other mode's reallocation, which runs
// before its compaction. The lease comes back with its window unchanged.
#[test]
fn relocate_reports_an_allocation_failure_and_keeps_the_lease() {
  for zeroize in [false, true] {
    let pool = HeapBufPool::new().with_zeroize_on_return(zeroize);
    let mut lease = pool.checkout(0).unwrap();
    lease.extend_from_slice(b"hello").unwrap();
    lease.consume(1).unwrap();
    let (spare_len, capacity) = (lease.spare_len(), lease.capacity());
    counting::fail_next_alloc();
    let refused = lease.relocate(4096).unwrap_err();
    match refused.error() {
      CheckoutError::Alloc(failed) => assert_eq!(failed.bytes(), 4096, "zeroize: {zeroize}"),
      other => panic!("zeroize: {zeroize}: wanted an allocation failure, got {other:?}"),
    }
    let lease = refused.into_lease();
    assert_eq!(lease.data(), b"ello", "zeroize: {zeroize}");
    assert_eq!(
      (lease.spare_len(), lease.capacity()),
      (spare_len, capacity),
      "zeroize: {zeroize}"
    );
  }
}

// A neighbour's slice offered to a full lease. The lease's spare is empty and
// starts one byte past its buffer, where the arena places the next block, so
// that block's slice starts exactly where the spare starts and passes the
// address test. The commit predicate's length bound refuses it, and so does
// `fill_with`'s own check of the new end against the capacity: a mutant
// fails this test only when it drops both. `commit_ok`'s unit tests hold the
// length bound alone.
#[test]
fn fill_with_refuses_a_neighbour_that_starts_at_the_spare() {
  counting::bump_next(2);
  let mut lease = HeapBufPool::new().checkout(256).unwrap();
  let fill = [0xA5; 256];
  while lease.spare_len() > 0 {
    let n = lease.spare_len().min(fill.len());
    lease.extend_from_slice(&fill[..n]).unwrap();
  }
  let neighbour: &'static mut [u8; 16] = Box::leak(Box::new([0x5A; 16]));
  let spare_start = lease.spare_mut().as_ptr().addr();
  assert_eq!(
    neighbour.as_ptr().addr(),
    spare_start,
    "the arena did not place the neighbour at the spare's start"
  );
  let len = lease.len();
  let filled = lease.fill_with(move |_| Ok::<&mut [u8], ()>(neighbour));
  assert_eq!(filled, Err(FillError::Detached));
  assert_eq!((lease.len(), lease.spare_len()), (len, 0));
}

#[test]
fn max_len_zero_allocates_nothing_and_refuses_nonzero() {
  let pool = HeapBufPool::new().with_max_len(0);
  let (lease, counts) = measure(|| pool.checkout(0).unwrap());
  assert_eq!(counts, Counts::default());
  assert_eq!(
    (lease.capacity(), lease.len(), lease.spare_len()),
    (0, 0, 0)
  );

  let (refused, counts) = measure(|| pool.checkout(1));
  assert_eq!(counts, Counts::default());
  match refused {
    Err(CheckoutError::Oversize(o)) => assert_eq!((o.requested(), o.limit()), (1, 0)),
    other => panic!("wanted Oversize(1, 0), got {other:?}"),
  }

  let (lease, counts) = measure(|| lease.relocate(0).unwrap());
  assert_eq!(counts, Counts::default());
  assert_eq!(lease.capacity(), 0);

  let refused = lease.relocate(1).unwrap_err();
  match refused.error() {
    CheckoutError::Oversize(o) => assert_eq!((o.requested(), o.limit()), (1, 0)),
    other => panic!("wanted Oversize(1, 0), got {other:?}"),
  }
  assert_eq!(refused.into_lease().capacity(), 0);
}
