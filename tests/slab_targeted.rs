//! The slab pool's targeted cases (design §6.2), for miri above all: adjacent
//! leases, a lease that outlives its pool, overlapping compaction, the
//! refused fills, the heap hand-over, relocation across backings, the wipe,
//! the commit predicate's case end to end, and a `fill_with` closure that re-enters the pool.
#![cfg(any(feature = "std", feature = "alloc"))]

use std::slice;

use memslab::{ClassSpec, FillError, LocalSlabPool, PoolConfig};

/// The committed bytes whose fate a case reads.
const SECRET: &[u8; 12] = b"SECRETSECRET";

fn pool(classes: &[ClassSpec]) -> LocalSlabPool {
  LocalSlabPool::new(PoolConfig::new().with_classes(classes)).expect("the pool builds")
}

#[test]
fn two_leases_interleave_their_writes() {
  let pool = pool(&[ClassSpec::new(4096, 2)]);
  let mut a = pool.checkout(0).unwrap();
  let mut b = pool.checkout(0).unwrap();
  assert_eq!(
    a.as_ptr().addr() + 4096,
    b.as_ptr().addr(),
    "the slots are adjacent"
  );
  let (mut want_a, mut want_b) = (Vec::new(), Vec::new());
  for round in 0..8_u8 {
    a.extend_from_slice(&[round; 8]).unwrap();
    b.extend_from_slice(&[!round; 8]).unwrap();
    want_a.extend_from_slice(&[round; 8]);
    want_b.extend_from_slice(&[!round; 8]);
    assert_eq!(a.data(), &want_a[..]);
    assert_eq!(b.data(), &want_b[..]);
  }
}

#[test]
fn a_lease_outlives_its_pool() {
  let pool = pool(&[ClassSpec::new(4096, 2)]);
  let clone = pool.clone();
  let mut lease = pool.checkout(0).unwrap();
  drop(pool);
  drop(clone);
  lease.extend_from_slice(b"after the pool").unwrap();
  lease.consume(6).unwrap();
  assert_eq!(lease.data(), b"the pool");
  lease.compact();
  let lease = lease.relocate(100).unwrap();
  assert_eq!(lease.data(), b"the pool");
  assert_eq!(lease.capacity(), 4096);
  drop(lease);
}

#[test]
fn compact_overlapping_ranges() {
  let pool = pool(&[ClassSpec::new(4096, 1)]);
  let pattern: Vec<u8> = (0..3000_u32).map(|i| i as u8).collect();
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(&pattern).unwrap();
  lease.consume(1000).unwrap();
  lease.compact();
  assert_eq!(lease.data(), &pattern[1000..]);
  assert_eq!(lease.spare_len(), 4096 - 2000);
}

#[test]
fn fill_with_detached_and_error_commit_nothing() {
  let pool = pool(&[ClassSpec::new(4096, 1)]);
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(b"kept").unwrap();
  let detached = lease.fill_with(|spare| {
    let written = spare[..2].write_copy_of_slice(b"xy");
    Ok::<_, ()>(&mut written[1..])
  });
  assert_eq!(detached, Err(FillError::Detached));
  let failed = lease.fill_with(|spare| {
    let _ = spare[..2].write_copy_of_slice(b"xy");
    Err::<&mut [u8], _>("boom")
  });
  assert_eq!(failed, Err(FillError::Inner("boom")));
  assert_eq!(lease.data(), b"kept");
  assert_eq!((lease.len(), lease.spare_len()), (4, 4092));
}

#[test]
fn heap_backed_into_vec_deallocates_with_its_layout() {
  let pool = pool(&[ClassSpec::new(4096, 1)]);
  let mut lease = pool.checkout(300_000).unwrap();
  assert!(lease.is_heap());
  lease.extend_from_slice(b"handed over").unwrap();
  let handed_over = lease.into_vec().unwrap();
  assert_eq!(handed_over, b"handed over");
  assert_eq!(handed_over.capacity(), 300_000);
  // The `Vec` frees the block with the layout it was allocated with, which
  // miri checks.
  drop(handed_over);
}

#[test]
fn relocate_to_a_larger_class_and_to_the_heap() {
  let pool = pool(&[ClassSpec::new(4096, 1), ClassSpec::new(8192, 1)]);
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(b"travels").unwrap();
  let lease = lease.relocate(5000).unwrap();
  assert_eq!(lease.slot().map(|(class, _)| class.index()), Some(1));
  assert_eq!(lease.data(), b"travels");
  let lease = lease.relocate(20_000).unwrap();
  assert!(lease.is_heap());
  assert_eq!(lease.data(), b"travels");
}

#[test]
fn the_wipe_zeroes_what_the_last_tenant_committed() {
  let config = PoolConfig::new()
    .with_classes(&[ClassSpec::new(4096, 1)])
    .with_zeroize_on_return(true);
  let pool = LocalSlabPool::new(config).unwrap();
  let mut lease = pool.checkout(0).unwrap();
  lease.spare_mut()[..12].write_copy_of_slice(SECRET);
  // SAFETY: the line above initialized the first 12 bytes of the spare.
  let committed = unsafe { lease.commit(12) };
  committed.unwrap();
  lease.consume(12).unwrap();
  lease.extend_from_slice(b"x").unwrap();
  drop(lease);
  let mut next = pool.checkout(0).unwrap();
  assert_eq!(next.slot().map(|(_, id)| id.get()), Some(0));
  let spare = next.spare_mut();
  // SAFETY: the last tenant of this slot committed these 12 bytes, and its
  // drop wrote zeroes over them, so they are initialized. The read is of a
  // slot that is out, never of a free one, so slot poisoning cannot trap it.
  let seen = unsafe { spare[..12].assume_init_ref() };
  assert_eq!(seen, [0; 12]);
}

/// §6.2's commit-predicate case, end to end. A full lease's spare starts at its live
/// neighbour's first byte, so a start-only test would commit the neighbour's
/// bytes as this lease's. This kills the pair: `commit_ok`'s length bound
/// together with `fill_with`'s capacity re-check. `commit_ok`'s unit
/// tests in `src/traits/tests.rs` hold the bound alone.
#[test]
fn full_lease_refuses_its_live_neighbours_slice() {
  let pool = pool(&[ClassSpec::new(4096, 2)]);
  let mut a = pool.checkout(0).unwrap();
  let mut b = pool.checkout(0).unwrap();
  b.extend_from_slice(&[0xAA; 16]).unwrap();
  a.extend_from_slice(&[0x55; 4096]).unwrap();
  // The premise: `a`'s empty spare starts where `b`'s data does.
  assert_eq!(a.spare_mut().as_ptr().addr(), b.data().as_ptr().addr());
  // A safe form of this case leaks `b` through `Box::leak`, which every leak
  // checker would report; the predicate cannot tell the two slices apart.
  //
  // SAFETY: `b`'s `[0, 16)` is committed, so initialized, and `b` is not
  // touched until this slice is dead, after the `fill_with` below.
  let neighbour: &mut [u8] = unsafe { slice::from_raw_parts_mut(b.as_mut_ptr(), 16) };
  let filled = a.fill_with(move |_| Ok::<&mut [u8], ()>(neighbour));
  assert_eq!(filled, Err(FillError::Detached));
  assert_eq!((a.len(), a.spare_len()), (4096, 0));
  assert_eq!(b.data(), &[0xAA; 16]);
}

/// The closure drops another lease of the same class, checks
/// out again and gets that slot back by LIFO, and drops the pool's last
/// handle. The fill still commits, and the arenas are freed once, when the
/// last lease drops; miri reports a leak or a double free.
#[test]
fn fill_with_closure_releases_checks_out_and_drops_the_pool() {
  let pool = pool(&[ClassSpec::new(4096, 3)]);
  let class = pool.class_for(0).unwrap();
  let mut a = pool.checkout_class(class).unwrap();
  let b = pool.checkout_class(class).unwrap();
  assert_eq!(b.slot().map(|(_, id)| id.get()), Some(1));
  let filled = a.fill_with(move |spare| {
    drop(b);
    let c = pool.checkout_class(class).unwrap();
    assert_eq!(c.slot().map(|(_, id)| id.get()), Some(1));
    drop(pool);
    drop(c);
    Ok::<_, ()>(spare[..4].write_copy_of_slice(b"abcd"))
  });
  assert_eq!(filled, Ok(4));
  assert_eq!(a.data(), b"abcd");
  drop(a);
}
