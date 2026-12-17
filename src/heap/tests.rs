use std::{format, panic, vec, vec::Vec};

use super::{HeapBufPool, HeapLease};
use crate::{
  BufLease, BufPool, CheckoutError, FillError, LeaseError, NoSpace, Oversize, Underflow,
};

fn pool() -> HeapBufPool {
  HeapBufPool::new()
}

/// A pool whose leases wipe on return.
fn wiping() -> HeapBufPool {
  HeapBufPool::new().with_zeroize_on_return(true)
}

/// A lease of the floor: at least 256 bytes.
fn lease() -> HeapLease {
  pool().checkout(0).unwrap()
}

/// A lease of the floor whose data is `bytes`.
fn lease_of(bytes: &[u8]) -> HeapLease {
  let mut lease = lease();
  lease.extend_from_slice(bytes).unwrap();
  lease
}

#[test]
fn checkout_zero_gets_the_floor() {
  let s = lease();
  assert!(s.capacity() >= 256);
  assert_eq!((s.len(), s.spare_len()), (0, s.capacity()));
}

#[test]
fn checkout_keeps_requests_above_the_floor() {
  assert!(pool().checkout(1000).unwrap().capacity() >= 1000);
}

#[test]
fn checkout_above_max_len_is_oversize() {
  assert_eq!(
    pool().with_max_len(4096).checkout(4097).unwrap_err(),
    CheckoutError::Oversize(Oversize::new(4097, 4096))
  );
}

#[test]
fn checkout_at_max_len_succeeds() {
  assert!(pool().with_max_len(4096).checkout(4096).unwrap().capacity() >= 4096);
}

#[test]
fn checkout_never_exceeds_a_small_max_len() {
  // The request itself is under test: the limit, not the floor. `Vec`
  // records the capacity `try_reserve_exact` asked for.
  assert_eq!(
    pool().with_max_len(100).checkout(50).unwrap().capacity(),
    100
  );
}

#[test]
fn checkout_of_usize_max_is_oversize() {
  assert_eq!(
    pool().checkout(usize::MAX).unwrap_err(),
    CheckoutError::Oversize(Oversize::new(usize::MAX, 16 << 20))
  );
}

#[test]
fn extend_then_data() {
  let s = lease_of(b"hello");
  assert_eq!(s.data(), b"hello");
  assert_eq!((s.len(), s.spare_len()), (5, s.capacity() - 5));
}

#[test]
fn extend_beyond_spare_is_refused_and_changes_nothing() {
  let mut s = lease();
  let len = s.capacity() - 6;
  s.extend_from_slice(&vec![7; len]).unwrap();
  assert_eq!(
    s.extend_from_slice(&[1; 7]),
    Err(LeaseError::NoSpace(NoSpace::new(7, 6)))
  );
  assert_eq!((s.len(), s.spare_len()), (len, 6));
}

#[test]
fn consume_advances_head_and_rewinds_when_empty() {
  let mut s = lease_of(b"hello");
  let cap = s.capacity();
  s.consume(2).unwrap();
  assert_eq!(s.data(), b"llo");
  assert_eq!(s.spare_len(), cap - 5);
  s.consume(3).unwrap();
  assert!(s.is_empty());
  assert_eq!(s.spare_len(), cap);
}

#[test]
fn consume_beyond_data_is_refused() {
  let mut s = lease_of(b"llo");
  assert_eq!(
    s.consume(4),
    Err(LeaseError::Underflow(Underflow::new(4, 3)))
  );
  assert_eq!(s.data(), b"llo");
}

#[test]
fn consume_and_commit_of_usize_max_are_refused() {
  let mut s = lease_of(b"ab");
  assert_eq!(
    s.consume(usize::MAX),
    Err(LeaseError::Underflow(Underflow::new(usize::MAX, 2)))
  );
  // SAFETY: `usize::MAX` is beyond the spare, so the commit is refused before
  // it vouches for a byte.
  let committed = unsafe { s.commit(usize::MAX) };
  assert_eq!(
    committed,
    Err(LeaseError::NoSpace(NoSpace::new(
      usize::MAX,
      s.capacity() - 2
    )))
  );
  assert_eq!(s.data(), b"ab");
}

#[test]
fn spare_excludes_the_consumed_prefix_until_compact() {
  let mut s = lease_of(&[1; 250]);
  let cap = s.capacity();
  s.consume(200).unwrap();
  assert_eq!((s.len(), s.spare_len()), (50, cap - 250));
  s.compact();
  assert_eq!(s.spare_len(), cap - 50);
}

#[test]
fn compact_moves_data_to_the_front() {
  let mut s = lease_of(b"hello");
  s.consume(2).unwrap();
  s.compact();
  assert_eq!(s.data(), b"llo");
  assert_eq!(s.spare_len(), s.capacity() - 3);
}

#[test]
fn clear_empties_the_window() {
  let mut s = lease_of(b"hello");
  s.clear();
  assert_eq!((s.len(), s.spare_len()), (0, s.capacity()));
}

#[test]
fn commit_marks_written_spare_bytes() {
  let mut s = lease();
  s.spare_mut()[..3].write_copy_of_slice(b"abc");
  // SAFETY: the line above initialized the first 3 bytes of the spare.
  let committed = unsafe { s.commit(3) };
  assert_eq!(committed, Ok(()));
  assert_eq!(s.data(), b"abc");
}

#[test]
fn commit_beyond_spare_is_refused() {
  let mut s = lease();
  let cap = s.capacity();
  // SAFETY: `cap + 1` is beyond the spare, which is the whole buffer, so the
  // commit is refused before it vouches for a byte.
  let committed = unsafe { s.commit(cap + 1) };
  assert_eq!(
    committed,
    Err(LeaseError::NoSpace(NoSpace::new(cap + 1, cap)))
  );
  assert_eq!(s.len(), 0);
}

#[test]
fn zero_length_operations_change_nothing() {
  let mut s = lease_of(b"ab");
  assert_eq!(s.extend_from_slice(&[]), Ok(()));
  assert_eq!(s.consume(0), Ok(()));
  // SAFETY: a commit of 0 bytes vouches for no byte.
  let committed = unsafe { s.commit(0) };
  assert_eq!(committed, Ok(()));
  assert_eq!(
    s.fill_with(|spare| Ok::<_, ()>(spare[..0].write_copy_of_slice(&[]))),
    Ok(0)
  );
  assert_eq!(s.data(), b"ab");
  assert_eq!(s.spare_len(), s.capacity() - 2);
}

#[test]
fn full_lease_refuses_every_write() {
  let mut s = lease();
  let cap = s.capacity();
  s.extend_from_slice(&vec![9; cap]).unwrap();
  assert_eq!(s.spare_mut().len(), 0);
  assert_eq!(
    s.extend_from_slice(&[1]),
    Err(LeaseError::NoSpace(NoSpace::new(1, 0)))
  );
  // SAFETY: the spare is empty, so a commit of 1 byte is refused before it
  // vouches for a byte.
  let committed = unsafe { s.commit(1) };
  assert_eq!(committed, Err(LeaseError::NoSpace(NoSpace::new(1, 0))));
  // The closure is lent an empty spare, so the most it can commit is nothing.
  // A neighbour's slice that starts at this spare's start is refused in
  // `tests/alloc_oracle.rs`, whose allocator can place one there.
  assert_eq!(
    s.fill_with(|spare| Ok::<_, ()>(spare.write_copy_of_slice(&[]))),
    Ok(0)
  );
  assert_eq!(s.len(), cap);
}

#[test]
fn fill_with_commits_a_prefix() {
  let mut s = lease();
  assert_eq!(
    s.fill_with(|spare| Ok::<_, ()>(spare[..4].write_copy_of_slice(b"wxyz"))),
    Ok(4)
  );
  assert_eq!(s.data(), b"wxyz");
}

#[test]
fn fill_with_detached_commits_nothing() {
  let mut s = lease();
  assert_eq!(
    s.fill_with(|_| Ok::<_, ()>(&mut [][..])),
    Err(FillError::Detached)
  );
  assert_eq!(s.len(), 0);
}

#[test]
fn fill_with_offset_slice_is_detached() {
  let mut s = lease();
  let filled = s.fill_with(|spare| {
    let written = spare[..3].write_copy_of_slice(b"abc");
    Ok::<_, ()>(&mut written[1..])
  });
  assert_eq!(filled, Err(FillError::Detached));
  assert_eq!(s.len(), 0);
}

#[test]
fn fill_with_error_commits_nothing() {
  let mut s = lease();
  let filled = s.fill_with(|spare| {
    let _ = spare[..2].write_copy_of_slice(b"xy");
    Err("boom")
  });
  assert_eq!(filled, Err(FillError::Inner("boom")));
  assert_eq!(s.len(), 0);
}

#[test]
fn fill_with_unwinding_closure_leaves_the_lease_unchanged() {
  let mut s = lease_of(b"ab");
  let unwound = panic::catch_unwind(panic::AssertUnwindSafe(|| {
    s.fill_with::<(), _>(|spare| {
      let _ = spare[..2].write_copy_of_slice(b"xy");
      panic!("the fill closure unwinds")
    })
  }));
  assert!(unwound.is_err());
  assert_eq!(s.data(), b"ab");
  assert_eq!(s.spare_len(), s.capacity() - 2);
  assert_eq!(s.extend_from_slice(b"c"), Ok(()));
  assert_eq!(s.data(), b"abc");
}

#[test]
fn debug_prints_no_bytes() {
  let s = lease_of(b"secret");
  assert_eq!(
    format!("{s:?}"),
    format!(
      "HeapLease {{ head: 0, end: 6, cap: {}, hwm: 6, zeroize: false }}",
      s.capacity()
    )
  );
}

#[test]
fn pool_debug_prints_its_settings() {
  assert_eq!(
    format!("{:?}", pool()),
    "HeapBufPool { zeroize_on_return: false, max_len: 16777216 }"
  );
}

#[test]
fn lease_and_pool_are_send_and_sync() {
  fn send_and_sync<T: Send + Sync>() {}
  send_and_sync::<HeapLease>();
  send_and_sync::<HeapBufPool>();
}

#[test]
fn trait_checkout_matches_inherent() {
  assert!(
    <HeapBufPool as BufPool>::checkout(&pool(), 10)
      .unwrap()
      .capacity()
      >= 256
  );
}

#[test]
fn trait_methods_forward_to_the_inherent_ones() {
  fn write_through<L: BufLease>(lease: &mut L) {
    lease.extend_from_slice(b"ab").unwrap();
    lease.spare_mut()[..1].write_copy_of_slice(b"c");
    // SAFETY: the line above initialized the first byte of the spare.
    let committed = unsafe { lease.commit(1) };
    committed.unwrap();
    let filled = lease.fill_with(|spare| Ok::<_, ()>(spare[..1].write_copy_of_slice(b"d")));
    assert_eq!(filled, Ok(1));
    lease.consume(1).unwrap();
    lease.data_mut()[0] = b'B';
    lease.compact();
  }
  let mut s = lease();
  write_through(&mut s);
  assert_eq!(BufLease::data(&s), b"Bcd");
  assert!(BufLease::capacity(&s) >= 256);
  assert_eq!(
    (BufLease::len(&s), BufLease::spare_len(&s)),
    (3, BufLease::capacity(&s) - 3)
  );
  BufLease::clear(&mut s);
  assert!(BufLease::is_empty(&s));
  let s = BufLease::relocate(s, 1000).unwrap();
  assert!(s.capacity() >= 1000);
}

#[test]
fn into_vec_returns_the_data_without_copy() {
  let mut s = lease_of(b"hello");
  s.consume(1).unwrap();
  s.compact();
  let p = s.data().as_ptr();
  let v = s.into_vec();
  assert_eq!(v, b"ello");
  assert_eq!(v.as_ptr(), p);
}

#[test]
fn into_vec_wipes_the_stale_tail_when_asked() {
  let mut s = wiping().checkout(0).unwrap();
  let cap = s.capacity();
  s.extend_from_slice(b"secret!!").unwrap();
  s.consume(3).unwrap();
  let mut v = s.into_vec();
  assert_eq!(v, b"ret!!");
  assert_eq!(v.capacity(), cap);
  let tail = &v.spare_capacity_mut()[..3];
  // SAFETY: `into_vec` zeroed these 3 bytes, the stale tail `[5, 8)`, so they
  // are initialized.
  let tail = unsafe { tail.assume_init_ref() };
  assert_eq!(tail, [0_u8; 3]);
}

#[test]
fn into_vec_keeps_the_tail_without_zeroize() {
  let mut s = lease_of(b"secret!!");
  s.consume(3).unwrap();
  let mut v = s.into_vec();
  assert_eq!(v, b"ret!!");
  let tail = &v.spare_capacity_mut()[..3];
  // SAFETY: these 3 bytes, `[5, 8)`, were committed as `t!!`. Compacting
  // copied the data below them and shortened the length, and no wipe ran, so
  // they are still initialized.
  let tail = unsafe { tail.assume_init_ref() };
  assert_eq!(tail, b"t!!");
}

#[test]
fn relocate_grows_and_keeps_the_data() {
  let mut s = lease_of(b"hello");
  s.consume(1).unwrap();
  let s = s.relocate(1000).unwrap();
  assert_eq!(s.data(), b"ello");
  assert!(s.capacity() >= 1000);
}

#[test]
fn relocate_within_capacity_only_compacts() {
  let mut s = lease_of(b"hello");
  let cap = s.capacity();
  s.consume(1).unwrap();
  let s = s.relocate(10).unwrap();
  assert_eq!(s.data(), b"ello");
  assert_eq!((s.capacity(), s.spare_len()), (cap, cap - 4));
}

#[test]
fn relocate_below_len_keeps_every_byte() {
  let bytes: Vec<u8> = (0..300_u16).map(|i| i as u8).collect();
  let mut s = pool().checkout(1000).unwrap();
  s.extend_from_slice(&bytes).unwrap();
  let s = s.relocate(10).unwrap();
  assert_eq!(s.data(), &bytes[..]);
  assert!(s.capacity() >= 300);
}

#[test]
fn relocate_above_max_len_returns_the_lease() {
  let mut s = pool().with_max_len(4096).checkout(0).unwrap();
  s.extend_from_slice(b"hi").unwrap();
  let e = s.relocate(4097).unwrap_err();
  assert_eq!(
    e.error(),
    CheckoutError::Oversize(Oversize::new(4097, 4096))
  );
  assert_eq!(e.into_lease().data(), b"hi");
}

#[test]
fn relocate_to_exactly_max_len_succeeds() {
  let mut s = pool().with_max_len(4096).checkout(0).unwrap();
  s.extend_from_slice(b"hi").unwrap();
  let s = s.relocate(4096).unwrap();
  assert_eq!(s.data(), b"hi");
  assert!(s.capacity() >= 4096);
}

#[test]
fn relocate_with_zeroize_moves_to_a_fresh_buffer() {
  let mut s = wiping().checkout(0).unwrap();
  s.extend_from_slice(b"hello").unwrap();
  s.consume(1).unwrap();
  let s = s.relocate(1000).unwrap();
  assert_eq!(s.data(), b"ello");
  // A fresh lease filled by one extend: `hwm` is the data's length, not the
  // old lease's 5, which an in-place growth would have kept.
  assert!(s.capacity() >= 1000);
  assert_eq!(
    format!("{s:?}"),
    format!(
      "HeapLease {{ head: 0, end: 4, cap: {}, hwm: 4, zeroize: true }}",
      s.capacity()
    )
  );
}
