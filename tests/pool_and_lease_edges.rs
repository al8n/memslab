//! Overflow bounds, high-concurrency live lease retention, `const`/`static`
//! pool construction, thread-independent construction, zero-capacity empty
//! appends, and lease `Option` niches.
#![cfg(any(feature = "std", feature = "alloc"))]

use core::mem::size_of;

use memslab::{
  BufLease, BufPool, CheckoutError, ClassSpec, HeapBufPool, HeapFallback, HeapLease, LeaseError,
  LocalSlabPool, PoolConfig, ScratchSlab, SharedLease, SlabLease,
};

#[test]
fn scratch_slab_rejects_overflowing_capacities() {
  let over_isize = (isize::MAX as usize) + 1;

  let err_isize = ScratchSlab::new(over_isize).unwrap_err();
  assert_eq!(err_isize.bytes(), over_isize);

  let err_max = ScratchSlab::new(usize::MAX).unwrap_err();
  assert_eq!(err_max.bytes(), usize::MAX);
}

#[test]
fn checkout_and_scratch_take_reject_huge_requests_without_overflow() {
  let over_isize = (isize::MAX as usize) + 1;

  for fallback in [
    HeapFallback::Never,
    HeapFallback::Oversize,
    HeapFallback::OversizeAndExhausted,
  ] {
    let pool = LocalSlabPool::new(
      PoolConfig::new()
        .with_classes(&[ClassSpec::new(4096, 2)])
        .with_fallback(fallback),
    )
    .expect("pool builds");

    assert!(matches!(
      pool.checkout(usize::MAX),
      Err(CheckoutError::Oversize(_))
    ));
    assert!(matches!(
      pool.checkout(over_isize),
      Err(CheckoutError::Oversize(_))
    ));

    let c0 = pool.class_for(4096).unwrap();
    let stats = pool.stats(c0).unwrap();
    assert_eq!(stats.free(), 2);

    let mut lease = pool.checkout(64).expect("pool remains usable");
    lease.extend_from_slice(b"ok").unwrap();
    assert_eq!(lease.data(), b"ok");
  }

  let mut scratch = ScratchSlab::new(64).expect("scratch builds");
  {
    let mut scope = scratch.scope();
    assert!(scope.take(usize::MAX).is_none());
    assert!(scope.take(over_isize).is_none());
    assert_eq!(scope.remaining(), 64);

    let first = scope.take(16).expect("first slice fits");
    first.fill(0x5A);
    assert_eq!(scope.remaining(), 48);

    // Cursor arithmetic must not wrap around after a non-zero offset.
    assert!(scope.take(usize::MAX).is_none());
    assert!(scope.take(usize::MAX - 8).is_none());
    assert!(scope.take(over_isize).is_none());
    assert_eq!(scope.remaining(), 48);

    let rest = scope.take(48).expect("remaining bytes stay available");
    assert_eq!(rest.len(), 48);
    assert_eq!(scope.remaining(), 0);
  }
}

#[test]
fn many_simultaneous_live_leases_preserve_data_across_classes() {
  // Keep Miri runtime compact while natively holding >1,000 live leases across
  // two size classes.
  let small_count: u16 = if cfg!(miri) { 128 } else { 1_024 };
  let large_count: u16 = if cfg!(miri) { 16 } else { 128 };

  let pool = LocalSlabPool::new(
    PoolConfig::new()
      .with_classes(&[
        ClassSpec::new(4096, small_count),
        ClassSpec::new(8192, large_count),
      ])
      .with_fallback(HeapFallback::Never),
  )
  .expect("pool builds");

  let c0 = pool.class_for(4096).unwrap();
  let c1 = pool.class_for(8192).unwrap();

  let mut small_leases = Vec::with_capacity(usize::from(small_count));
  for i in 0..small_count {
    let mut lease = pool.checkout(2000).expect("small slot available");
    let tag = i.to_be_bytes();
    let payload = [tag[0], tag[1], tag[0] ^ 0xA5, tag[1] ^ 0x5A];
    lease.extend_from_slice(&payload).unwrap();
    small_leases.push((i, lease));
  }
  assert_eq!(pool.stats(c0).unwrap().free(), 0);
  assert!(matches!(
    pool.checkout(2000),
    Err(CheckoutError::Exhausted(_))
  ));

  let mut large_leases = Vec::with_capacity(usize::from(large_count));
  for i in 0..large_count {
    let mut lease = pool.checkout(5000).expect("large slot available");
    let tag = i.to_le_bytes();
    let payload = [0xEE, tag[0], tag[1], 0xFF];
    lease.extend_from_slice(&payload).unwrap();
    large_leases.push((i, lease));
  }
  assert_eq!(pool.stats(c1).unwrap().free(), 0);
  assert!(matches!(
    pool.checkout(5000),
    Err(CheckoutError::Exhausted(_))
  ));

  // Verify every simultaneously held lease kept its exact bytes untouched.
  for (i, lease) in &small_leases {
    let tag = i.to_be_bytes();
    assert_eq!(
      lease.data(),
      &[tag[0], tag[1], tag[0] ^ 0xA5, tag[1] ^ 0x5A]
    );
  }
  for (i, lease) in &large_leases {
    let tag = i.to_le_bytes();
    assert_eq!(lease.data(), &[0xEE, tag[0], tag[1], 0xFF]);
  }

  // Drop in reverse order and confirm full slot reclamation.
  while let Some((_, lease)) = small_leases.pop() {
    drop(lease);
  }
  while let Some((_, lease)) = large_leases.pop() {
    drop(lease);
  }
  assert_eq!(pool.stats(c0).unwrap().free(), small_count);
  assert_eq!(pool.stats(c1).unwrap().free(), large_count);

  let reused = pool
    .checkout(1024)
    .expect("pool serves again after release");
  assert!(reused.is_empty());
}

#[test]
fn heap_buf_pool_const_and_static_construction() {
  const CONST_POOL: HeapBufPool = HeapBufPool::new()
    .with_max_len(1024)
    .with_zeroize_on_return(true);
  static STATIC_POOL: HeapBufPool = HeapBufPool::new().with_max_len(2048);

  assert_eq!(CONST_POOL.max_len(), 1024);
  assert!(CONST_POOL.zeroize_on_return());
  assert_eq!(STATIC_POOL.max_len(), 2048);
  assert!(!STATIC_POOL.zeroize_on_return());

  let mut a = CONST_POOL.checkout(64).expect("const pool checkout");
  a.extend_from_slice(b"const-pool").unwrap();
  assert_eq!(a.data(), b"const-pool");
  assert!(matches!(
    CONST_POOL.checkout(1025),
    Err(CheckoutError::Oversize(_))
  ));

  let mut b = STATIC_POOL.checkout(512).expect("static pool checkout");
  b.extend_from_slice(b"static-pool").unwrap();
  assert_eq!(b.data(), b"static-pool");
  assert!(matches!(
    STATIC_POOL.checkout(2049),
    Err(CheckoutError::Oversize(_))
  ));
}

#[cfg(all(feature = "std", not(target_family = "wasm")))]
#[test]
fn independent_pools_and_scratch_slabs_on_concurrent_threads_do_not_race() {
  let threads: usize = if cfg!(miri) { 2 } else { 4 };
  let rounds: usize = if cfg!(miri) { 8 } else { 48 };

  std::thread::scope(|s| {
    for tid in 0..threads {
      s.spawn(move || {
        for round in 0..rounds {
          let mut zero_scratch = ScratchSlab::new(0).expect("zero scratch builds");
          {
            let mut sc = zero_scratch.scope();
            assert_eq!(sc.take(0).unwrap().len(), 0);
            assert!(sc.take(1).is_none());
          }

          let mut scratch = ScratchSlab::new(128).expect("scratch builds");
          {
            let mut sc = scratch.scope();
            let a = sc.take(0).unwrap();
            assert!(a.is_empty());
            let b = sc.take(32).unwrap();
            let fill = ((tid * 31 + round) & 0xFF) as u8;
            b.fill(fill);
            assert!(b.iter().all(|&byte| byte == fill));
          }

          let slab_pool = LocalSlabPool::new(
            PoolConfig::new()
              .with_classes(&[ClassSpec::new(4096, 2)])
              .with_fallback(HeapFallback::Never),
          )
          .expect("slab pool builds");
          let mut lease = slab_pool.checkout(0).expect("checkout succeeds");
          lease.extend_from_slice(&[tid as u8, round as u8]).unwrap();
          assert_eq!(lease.data(), &[tid as u8, round as u8]);
          drop(lease);

          let heap_pool = HeapBufPool::new().with_max_len(512);
          let mut hlease = heap_pool.checkout(0).expect("heap checkout succeeds");
          hlease.extend_from_slice(b"thread").unwrap();
          assert_eq!(hlease.data(), b"thread");
        }
      });
    }
  });
}

#[test]
fn zero_capacity_and_full_leases_accept_empty_extend_from_slice() {
  // Zero-capacity HeapLease (max_len == 0).
  let zero_pool = HeapBufPool::new().with_max_len(0);
  let mut zero_lease = BufPool::checkout(&zero_pool, 0).expect("zero-cap checkout");
  assert_eq!(zero_lease.capacity(), 0);
  assert_eq!(zero_lease.len(), 0);
  assert!(zero_lease.is_empty());
  assert_eq!(zero_lease.spare_len(), 0);

  zero_lease
    .extend_from_slice(&[])
    .expect("empty slice into zero-cap heap lease succeeds");
  BufLease::extend_from_slice(&mut zero_lease, &[])
    .expect("trait empty slice into zero-cap heap lease succeeds");
  assert_eq!(zero_lease.len(), 0);
  assert!(zero_lease.is_empty());
  assert_eq!(zero_lease.data(), b"");
  assert_eq!(zero_lease.spare_len(), 0);
  assert!(matches!(
    zero_lease.extend_from_slice(&[1]),
    Err(LeaseError::NoSpace(_))
  ));

  // Full (zero remaining spare) slab-backed and heap-backed SlabLeases.
  let slab_pool = LocalSlabPool::new(
    PoolConfig::new()
      .with_classes(&[ClassSpec::new(4096, 1)])
      .with_fallback(HeapFallback::OversizeAndExhausted),
  )
  .expect("slab pool builds");

  let mut slab_lease = slab_pool.checkout(4096).expect("slab slot");
  let full_slab = vec![0xAB_u8; slab_lease.capacity()];
  slab_lease.extend_from_slice(&full_slab).unwrap();
  assert_eq!(slab_lease.spare_len(), 0);
  slab_lease
    .extend_from_slice(&[])
    .expect("empty slice into full slab lease succeeds");
  assert_eq!(slab_lease.len(), full_slab.len());
  assert_eq!(slab_lease.data(), full_slab.as_slice());

  let mut heap_slab_lease = slab_pool.checkout(4096).expect("heap fallback lease");
  assert!(heap_slab_lease.is_heap());
  let full_heap = vec![0xCD_u8; heap_slab_lease.capacity()];
  heap_slab_lease.extend_from_slice(&full_heap).unwrap();
  assert_eq!(heap_slab_lease.spare_len(), 0);
  heap_slab_lease
    .extend_from_slice(&[])
    .expect("empty slice into full heap-backed slab lease succeeds");
  assert_eq!(heap_slab_lease.len(), full_heap.len());
  assert_eq!(heap_slab_lease.data(), full_heap.as_slice());
}

#[test]
fn lease_handles_preserve_option_niches_and_bounded_size() {
  assert_eq!(size_of::<Option<SlabLease>>(), size_of::<SlabLease>());
  assert_eq!(size_of::<Option<HeapLease>>(), size_of::<HeapLease>());
  assert_eq!(size_of::<Option<SharedLease>>(), size_of::<SharedLease>());

  #[cfg(target_pointer_width = "64")]
  {
    assert_eq!(size_of::<SlabLease>(), 56);
    assert!(size_of::<HeapLease>() <= 48);
    assert!(size_of::<SharedLease>() <= 40);
  }
}
