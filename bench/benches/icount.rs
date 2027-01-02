//! Deterministic instruction-count and zero-noise allocation benchmark driver for `memslab`.
//!
//! Exercises every public pool, lease, scratch slab, and recycled `Vec` cache operation for
//! `ci/bench/icount_run.py` under Valgrind Callgrind (two-point `k1`/`k2` iteration differencing)
//! and exact zero-noise allocation counting.

#![forbid(unsafe_op_in_unsafe_fn)]

#[cfg(not(miri))]
mod driver {
  use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::{Cell, RefCell},
    env,
    hint::black_box,
    mem::MaybeUninit,
    process,
    sync::atomic::{AtomicBool, Ordering},
  };

  use memslab::{
    ClassSpec, HeapBufPool, HeapLease, LocalSlabPool, LocalVecCache, PoolConfig, Recycled,
    ScratchSlab, SizeClass, SlabLease, VecCacheConfig,
  };

  const GOLDEN: u64 = 0x9E37_79B9_7F4A_7C15;
  const ACC_INIT: u64 = 0xCAFE_BABE_DEAD_BEEF;
  const KIB: [u8; 1024] = [0x5A; 1024];
  const CHUNK_64: [u8; 64] = [0x3C; 64];
  const OPS: usize = 256;
  const CHURN_SLOTS: usize = 64;
  const WARMUP_ITERS: usize = 4;

  static COUNTING_ACTIVE: AtomicBool = AtomicBool::new(false);

  thread_local! {
    static ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
    static ALLOC_BYTES: Cell<usize> = const { Cell::new(0) };
    static LIVE_BYTES: Cell<usize> = const { Cell::new(0) };
    static PEAK_BYTES: Cell<usize> = const { Cell::new(0) };
  }

  struct CountingAllocator;

  // SAFETY: Every method forwards directly to `std::alloc::System` with identical arguments,
  // upholding `GlobalAlloc`'s contract exactly as `System` does. Bookkeeping runs only while
  // `COUNTING_ACTIVE` is true and accesses `const`-initialized `Cell` thread-locals via `try_with`,
  // never allocating or re-entering the global allocator.
  unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
      // SAFETY: Caller upholds `GlobalAlloc::alloc`'s contract, forwarded verbatim to `System`.
      let ptr = unsafe { System.alloc(layout) };
      if !ptr.is_null() && COUNTING_ACTIVE.load(Ordering::Relaxed) {
        record_alloc(layout.size());
      }
      ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
      // SAFETY: Caller upholds `GlobalAlloc::alloc_zeroed`'s contract, forwarded verbatim to
      // `System`.
      let ptr = unsafe { System.alloc_zeroed(layout) };
      if !ptr.is_null() && COUNTING_ACTIVE.load(Ordering::Relaxed) {
        record_alloc(layout.size());
      }
      ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
      // SAFETY: Caller upholds `GlobalAlloc::realloc`'s contract (`ptr` originated from `System`
      // with `layout`), forwarded verbatim to `System`.
      let out = unsafe { System.realloc(ptr, layout, new_size) };
      if !out.is_null() && COUNTING_ACTIVE.load(Ordering::Relaxed) {
        record_realloc(layout.size(), new_size);
      }
      out
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
      if COUNTING_ACTIVE.load(Ordering::Relaxed) {
        record_dealloc(layout.size());
      }
      // SAFETY: Caller upholds `GlobalAlloc::dealloc`'s contract (`ptr` originated from `System`
      // with `layout`), forwarded verbatim to `System`.
      unsafe { System.dealloc(ptr, layout) }
    }
  }

  #[global_allocator]
  static ALLOCATOR: CountingAllocator = CountingAllocator;

  fn record_alloc(size: usize) {
    let _ = ALLOC_COUNT.try_with(|c| c.set(c.get().saturating_add(1)));
    let _ = ALLOC_BYTES.try_with(|b| b.set(b.get().saturating_add(size)));
    let _ = LIVE_BYTES.try_with(|live| {
      let now = live.get().saturating_add(size);
      live.set(now);
      let _ = PEAK_BYTES.try_with(|peak| {
        if now > peak.get() {
          peak.set(now);
        }
      });
    });
  }

  fn record_realloc(old_size: usize, new_size: usize) {
    let _ = ALLOC_COUNT.try_with(|c| c.set(c.get().saturating_add(1)));
    let _ = ALLOC_BYTES.try_with(|b| b.set(b.get().saturating_add(new_size)));
    let _ = LIVE_BYTES.try_with(|live| {
      let now = if new_size >= old_size {
        live.get().saturating_add(new_size - old_size)
      } else {
        live.get().saturating_sub(old_size - new_size)
      };
      live.set(now);
      let _ = PEAK_BYTES.try_with(|peak| {
        if now > peak.get() {
          peak.set(now);
        }
      });
    });
  }

  fn record_dealloc(size: usize) {
    let _ = LIVE_BYTES.try_with(|live| live.set(live.get().saturating_sub(size)));
  }

  #[derive(Debug, Clone, Copy, PartialEq, Eq)]
  struct AllocStats {
    alloc_count: usize,
    alloc_bytes: usize,
    peak_bytes: usize,
  }

  struct CountingGuard;

  impl Drop for CountingGuard {
    fn drop(&mut self) {
      COUNTING_ACTIVE.store(false, Ordering::Relaxed);
    }
  }

  fn measure_alloc(body: impl FnOnce() -> u64) -> (u64, AllocStats) {
    ALLOC_COUNT.with(|c| c.set(0));
    ALLOC_BYTES.with(|b| b.set(0));
    LIVE_BYTES.with(|l| l.set(0));
    PEAK_BYTES.with(|p| p.set(0));

    COUNTING_ACTIVE.store(true, Ordering::Relaxed);
    let guard = CountingGuard;
    let checksum = black_box(body());
    drop(guard);

    let stats = AllocStats {
      alloc_count: ALLOC_COUNT.with(Cell::get),
      alloc_bytes: ALLOC_BYTES.with(Cell::get),
      peak_bytes: PEAK_BYTES.with(Cell::get),
    };
    (checksum, stats)
  }

  #[inline]
  const fn fold(acc: u64, tag: u64) -> u64 {
    acc.rotate_left(7).wrapping_add(tag).wrapping_mul(GOLDEN)
  }

  enum Fixture {
    Slab {
      pool: LocalSlabPool,
      class_16k: SizeClass,
    },
    SlabFallback(LocalSlabPool),
    SlabLease {
      _pool: LocalSlabPool,
      lease: RefCell<SlabLease>,
    },
    SlabChurn {
      pool: LocalSlabPool,
      leases: RefCell<Vec<SlabLease>>,
    },
    Heap(HeapBufPool),
    HeapLease {
      _pool: HeapBufPool,
      lease: RefCell<HeapLease>,
    },
    Scratch(RefCell<ScratchSlab>),
    VecCache(LocalVecCache),
  }

  struct Case {
    name: &'static str,
    expect_zero_alloc: bool,
    build: fn() -> Fixture,
    run: fn(&Fixture) -> u64,
  }

  fn build_slab() -> Fixture {
    let pool = LocalSlabPool::new(PoolConfig::new()).expect("build LocalSlabPool");
    let class_16k = pool.class_for(16 * 1024).expect("16 KiB class");
    // Prime one slot checkout/return so arena pages are resident before measurement.
    drop(pool.checkout_class(class_16k).expect("prime 16 KiB slot"));
    drop(pool.checkout(64 * 1024).expect("prime 64 KiB slot"));
    Fixture::Slab { pool, class_16k }
  }

  fn build_slab_fallback() -> Fixture {
    // One 4 KiB class so an 8 KiB checkout takes the heap-backed fallback path
    // while staying well below the system allocator's mmap threshold.
    let pool = LocalSlabPool::new(PoolConfig::new().with_classes(&[ClassSpec::new(4096, 4)]))
      .expect("build fallback LocalSlabPool");
    Fixture::SlabFallback(pool)
  }

  fn build_slab_wiping() -> Fixture {
    let pool = LocalSlabPool::new(PoolConfig::new().with_zeroize_on_return(true))
      .expect("build wiping LocalSlabPool");
    let class_16k = pool.class_for(16 * 1024).expect("16 KiB class");
    drop(pool.checkout_class(class_16k).expect("prime wiping slot"));
    Fixture::Slab { pool, class_16k }
  }

  fn build_slab_lease() -> Fixture {
    let pool = LocalSlabPool::new(PoolConfig::new()).expect("build LocalSlabPool");
    let lease = pool.checkout(16 * 1024).expect("checkout 16 KiB lease");
    Fixture::SlabLease {
      _pool: pool,
      lease: RefCell::new(lease),
    }
  }

  fn build_slab_churn() -> Fixture {
    let pool = LocalSlabPool::new(PoolConfig::new()).expect("build LocalSlabPool");
    let leases: Vec<SlabLease> = (0..CHURN_SLOTS)
      .map(|_| pool.checkout(4096).expect("checkout 4 KiB churn slot"))
      .collect();
    Fixture::SlabChurn {
      pool,
      leases: RefCell::new(leases),
    }
  }

  fn build_heap() -> Fixture {
    Fixture::Heap(HeapBufPool::new())
  }

  fn build_heap_lease() -> Fixture {
    let pool = HeapBufPool::new();
    let lease = pool
      .checkout(16 * 1024)
      .expect("checkout 16 KiB heap lease");
    Fixture::HeapLease {
      _pool: pool,
      lease: RefCell::new(lease),
    }
  }

  fn build_scratch() -> Fixture {
    Fixture::Scratch(RefCell::new(
      ScratchSlab::new(32 << 10).expect("build 32 KiB ScratchSlab"),
    ))
  }

  fn build_scratch_wipe() -> Fixture {
    Fixture::Scratch(RefCell::new(
      ScratchSlab::new(32 << 10)
        .expect("build 32 KiB ScratchSlab")
        .with_wipe(true),
    ))
  }

  fn build_vec_cache() -> Fixture {
    Fixture::VecCache(
      LocalVecCache::new(VecCacheConfig::new(4, 16_384)).expect("build LocalVecCache"),
    )
  }

  fn build_vec_cache_wipe() -> Fixture {
    Fixture::VecCache(
      LocalVecCache::new(VecCacheConfig::new(4, 16_384).with_zeroize_on_return(true))
        .expect("build wiping LocalVecCache"),
    )
  }

  #[inline(never)]
  fn run_slab_checkout_return(f: &Fixture) -> u64 {
    let Fixture::Slab { pool, .. } = f else {
      unreachable!()
    };
    let pool = black_box(pool);
    let mut acc = ACC_INIT;
    for _ in 0..OPS {
      let lease = pool.checkout(black_box(16 * 1024)).expect("checkout");
      acc = fold(acc, lease.capacity() as u64);
      drop(lease);
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_slab_checkout_class(f: &Fixture) -> u64 {
    let Fixture::Slab { pool, class_16k } = f else {
      unreachable!()
    };
    let pool = black_box(pool);
    let class = black_box(*class_16k);
    let mut acc = ACC_INIT;
    for _ in 0..OPS {
      let lease = pool.checkout_class(class).expect("checkout_class");
      acc = fold(acc, lease.capacity() as u64);
      drop(lease);
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_slab_checkout_slot(f: &Fixture) -> u64 {
    let Fixture::Slab { pool, class_16k } = f else {
      unreachable!()
    };
    let pool = black_box(pool);
    let class = black_box(*class_16k);
    let mut acc = ACC_INIT;
    for _ in 0..OPS {
      let lease = pool.checkout_slot(class).expect("checkout_slot");
      acc = fold(acc, lease.capacity() as u64);
      drop(lease);
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_slab_churn_64(f: &Fixture) -> u64 {
    let Fixture::SlabChurn { pool, leases } = f else {
      unreachable!()
    };
    let pool = black_box(pool);
    let mut leases = leases.borrow_mut();
    let mut state = GOLDEN;
    let mut acc = ACC_INIT;
    for _ in 0..OPS {
      state ^= state << 13;
      state ^= state >> 7;
      state ^= state << 17;
      let idx = (state as usize) % CHURN_SLOTS;
      let old = leases.swap_remove(idx);
      acc = fold(acc, old.capacity() as u64);
      drop(old);
      leases.push(pool.checkout(black_box(4096)).expect("churn checkout"));
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_slab_window_extend_consume_compact(f: &Fixture) -> u64 {
    let Fixture::SlabLease { lease, .. } = f else {
      unreachable!()
    };
    let mut lease = lease.borrow_mut();
    let mut acc = ACC_INIT;
    for _ in 0..OPS {
      lease.extend_from_slice(&KIB).expect("extend 1");
      lease.extend_from_slice(&KIB).expect("extend 2");
      lease.consume(KIB.len()).expect("consume");
      lease.compact();
      acc = fold(acc, lease.len() as u64 ^ u64::from(lease.data()[0]));
      lease.clear();
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_slab_window_fill_with(f: &Fixture) -> u64 {
    let Fixture::SlabLease { lease, .. } = f else {
      unreachable!()
    };
    let mut lease = lease.borrow_mut();
    let mut acc = ACC_INIT;
    for _ in 0..OPS {
      let n = lease
        .fill_with::<(), _>(|spare: &mut [MaybeUninit<u8>]| {
          Ok(spare[..CHUNK_64.len()].write_copy_of_slice(&CHUNK_64))
        })
        .expect("fill_with");
      acc = fold(acc, n as u64 ^ u64::from(lease.data()[0]));
      lease.consume(n).expect("consume");
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_slab_relocate(f: &Fixture) -> u64 {
    let Fixture::Slab { pool, .. } = f else {
      unreachable!()
    };
    let pool = black_box(pool);
    let mut acc = ACC_INIT;
    for _ in 0..128 {
      let mut lease = pool.checkout(16 * 1024).expect("checkout 16k");
      lease.extend_from_slice(&KIB).expect("extend");
      let grown = lease.relocate(black_box(64 * 1024)).expect("relocate");
      acc = fold(acc, grown.capacity() as u64 ^ grown.len() as u64);
      drop(grown);
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_slab_into_shared(f: &Fixture) -> u64 {
    let Fixture::Slab { pool, class_16k } = f else {
      unreachable!()
    };
    let pool = black_box(pool);
    let class = black_box(*class_16k);
    let mut acc = ACC_INIT;
    for _ in 0..OPS {
      let mut lease = pool.checkout_class(class).expect("checkout");
      lease.extend_from_slice(&CHUNK_64).expect("extend");
      let shared = lease.into_shared().expect("into_shared");
      let clone = shared.clone();
      acc = fold(acc, clone.data().len() as u64 ^ u64::from(shared.data()[0]));
      drop(clone);
      drop(shared);
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_slab_into_vec(f: &Fixture) -> u64 {
    let Fixture::SlabFallback(pool) = f else {
      unreachable!()
    };
    let pool = black_box(pool);
    let mut acc = ACC_INIT;
    for _ in 0..64 {
      let mut lease = pool.checkout(black_box(8192)).expect("fallback checkout");
      lease.extend_from_slice(&KIB).expect("extend");
      lease.consume(CHUNK_64.len()).expect("consume");
      let v = lease.into_vec().expect("heap-backed into_vec");
      acc = fold(acc, v.len() as u64 ^ u64::from(v[0]));
      drop(v);
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_slab_to_vec(f: &Fixture) -> u64 {
    let Fixture::Slab { pool, class_16k } = f else {
      unreachable!()
    };
    let pool = black_box(pool);
    let class = black_box(*class_16k);
    let mut acc = ACC_INIT;
    for _ in 0..128 {
      let mut lease = pool.checkout_class(class).expect("checkout");
      lease.extend_from_slice(&KIB).expect("extend");
      let v = lease.to_vec().expect("to_vec");
      acc = fold(acc, v.len() as u64 ^ u64::from(v[0]));
      drop(v);
      drop(lease);
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_slab_wipe_return(f: &Fixture) -> u64 {
    let Fixture::Slab { pool, class_16k } = f else {
      unreachable!()
    };
    let pool = black_box(pool);
    let class = black_box(*class_16k);
    let mut acc = ACC_INIT;
    for _ in 0..128 {
      let mut lease = pool.checkout_class(class).expect("checkout");
      lease.extend_from_slice(&KIB).expect("extend");
      acc = fold(acc, lease.len() as u64);
      drop(lease);
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_slab_trim(f: &Fixture) -> u64 {
    let Fixture::Slab { pool, class_16k } = f else {
      unreachable!()
    };
    let pool = black_box(pool);
    let class = black_box(*class_16k);
    let mut acc = ACC_INIT;
    for _ in 0..32 {
      let a = pool.checkout_class(class).expect("checkout a");
      let b = pool.checkout_class(class).expect("checkout b");
      acc = fold(acc, a.capacity() as u64 ^ b.capacity() as u64);
      drop(a);
      drop(b);
      let trimmed = black_box(pool.trim(4));
      let _ = trimmed;
      acc = fold(acc, 1);
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_heap_checkout_return(f: &Fixture) -> u64 {
    let Fixture::Heap(pool) = f else {
      unreachable!()
    };
    let pool = black_box(pool);
    let mut acc = ACC_INIT;
    for _ in 0..64 {
      let mut lease = pool.checkout(black_box(4096)).expect("heap checkout");
      lease.extend_from_slice(&CHUNK_64).expect("extend");
      acc = fold(acc, lease.len() as u64 ^ u64::from(lease.data()[0]));
      drop(lease);
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_heap_window_ops(f: &Fixture) -> u64 {
    let Fixture::HeapLease { lease, .. } = f else {
      unreachable!()
    };
    let mut lease = lease.borrow_mut();
    let mut acc = ACC_INIT;
    for _ in 0..OPS {
      let n = lease
        .fill_with::<(), _>(|spare: &mut [MaybeUninit<u8>]| {
          Ok(spare[..CHUNK_64.len()].write_copy_of_slice(&CHUNK_64))
        })
        .expect("heap fill_with");
      lease.extend_from_slice(&CHUNK_64).expect("heap extend");
      lease.consume(n).expect("heap consume");
      lease.compact();
      acc = fold(acc, lease.len() as u64 ^ u64::from(lease.data()[0]));
      lease.clear();
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_heap_into_vec(f: &Fixture) -> u64 {
    let Fixture::Heap(pool) = f else {
      unreachable!()
    };
    let pool = black_box(pool);
    let mut acc = ACC_INIT;
    for _ in 0..64 {
      let mut lease = pool.checkout(black_box(4096)).expect("heap checkout");
      lease.extend_from_slice(&KIB).expect("extend");
      lease.consume(CHUNK_64.len()).expect("consume");
      let v = lease.into_vec();
      acc = fold(acc, v.len() as u64 ^ u64::from(v[0]));
      drop(v);
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_heap_relocate(f: &Fixture) -> u64 {
    let Fixture::Heap(pool) = f else {
      unreachable!()
    };
    let pool = black_box(pool);
    let mut acc = ACC_INIT;
    for _ in 0..64 {
      let mut lease = pool.checkout(black_box(16 * 1024)).expect("heap checkout");
      lease.extend_from_slice(&KIB).expect("extend");
      lease.consume(CHUNK_64.len()).expect("consume");
      let grown = lease.relocate(black_box(64 * 1024)).expect("heap relocate");
      acc = fold(
        acc,
        grown.capacity() as u64 ^ grown.len() as u64 ^ u64::from(grown.data()[0]),
      );
      drop(grown);
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_scratch_scope_take(f: &Fixture) -> u64 {
    let Fixture::Scratch(slab) = f else {
      unreachable!()
    };
    let mut slab = slab.borrow_mut();
    let mut acc = ACC_INIT;
    for _ in 0..OPS {
      let mut scope = slab.scope();
      let a = scope.take(black_box(256)).expect("take 256");
      a[0] = 0x5A;
      let b = scope.take(black_box(4096)).expect("take 4096");
      b[0] = 0xA5;
      acc = fold(acc, (b.len() as u64) ^ u64::from(b[0]));
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_scratch_try_borrow(f: &Fixture) -> u64 {
    let Fixture::Scratch(slab) = f else {
      unreachable!()
    };
    let slab = slab.borrow();
    let mut acc = ACC_INIT;
    for _ in 0..OPS {
      let mut guard = slab.try_borrow().expect("try_borrow");
      let mut scope = guard.scope();
      let slice = scope.take(black_box(1024)).expect("take 1024");
      slice[0] = 0x5A;
      acc = fold(acc, (slice.len() as u64) ^ u64::from(slice[0]));
    }
    black_box(acc)
  }

  #[inline(never)]
  fn run_vec_cache_take_recycle(f: &Fixture) -> u64 {
    let Fixture::VecCache(cache) = f else {
      unreachable!()
    };
    let cache = black_box(cache);
    let mut acc = ACC_INIT;
    for _ in 0..OPS {
      let mut v = cache.take().expect("vec_cache take");
      v.extend_from_slice(&KIB);
      acc = fold(acc, v.len() as u64 ^ u64::from(v[0]));
      assert_eq!(cache.recycle(v), Recycled::Cached);
    }
    black_box(acc)
  }

  const CASES: &[Case] = &[
    Case {
      name: "slab_checkout_return",
      expect_zero_alloc: true,
      build: build_slab,
      run: run_slab_checkout_return,
    },
    Case {
      name: "slab_checkout_class",
      expect_zero_alloc: true,
      build: build_slab,
      run: run_slab_checkout_class,
    },
    Case {
      name: "slab_checkout_slot",
      expect_zero_alloc: true,
      build: build_slab,
      run: run_slab_checkout_slot,
    },
    Case {
      name: "slab_churn_64",
      expect_zero_alloc: true,
      build: build_slab_churn,
      run: run_slab_churn_64,
    },
    Case {
      name: "slab_window_extend_consume_compact",
      expect_zero_alloc: true,
      build: build_slab_lease,
      run: run_slab_window_extend_consume_compact,
    },
    Case {
      name: "slab_window_fill_with",
      expect_zero_alloc: true,
      build: build_slab_lease,
      run: run_slab_window_fill_with,
    },
    Case {
      name: "slab_relocate",
      expect_zero_alloc: true,
      build: build_slab,
      run: run_slab_relocate,
    },
    Case {
      name: "slab_into_shared",
      expect_zero_alloc: true,
      build: build_slab,
      run: run_slab_into_shared,
    },
    Case {
      name: "slab_into_vec",
      expect_zero_alloc: false,
      build: build_slab_fallback,
      run: run_slab_into_vec,
    },
    Case {
      name: "slab_to_vec",
      expect_zero_alloc: false,
      build: build_slab,
      run: run_slab_to_vec,
    },
    Case {
      name: "slab_wipe_return",
      expect_zero_alloc: true,
      build: build_slab_wiping,
      run: run_slab_wipe_return,
    },
    Case {
      name: "slab_trim",
      expect_zero_alloc: true,
      build: build_slab,
      run: run_slab_trim,
    },
    Case {
      name: "heap_checkout_return",
      expect_zero_alloc: false,
      build: build_heap,
      run: run_heap_checkout_return,
    },
    Case {
      name: "heap_window_ops",
      expect_zero_alloc: true,
      build: build_heap_lease,
      run: run_heap_window_ops,
    },
    Case {
      name: "heap_into_vec",
      expect_zero_alloc: false,
      build: build_heap,
      run: run_heap_into_vec,
    },
    Case {
      name: "heap_relocate",
      expect_zero_alloc: false,
      build: build_heap,
      run: run_heap_relocate,
    },
    Case {
      name: "scratch_scope_take",
      expect_zero_alloc: true,
      build: build_scratch,
      run: run_scratch_scope_take,
    },
    Case {
      name: "scratch_scope_take_wipe",
      expect_zero_alloc: true,
      build: build_scratch_wipe,
      run: run_scratch_scope_take,
    },
    Case {
      name: "scratch_try_borrow",
      expect_zero_alloc: true,
      build: build_scratch,
      run: run_scratch_try_borrow,
    },
    Case {
      name: "vec_cache_take_recycle",
      expect_zero_alloc: true,
      build: build_vec_cache,
      run: run_vec_cache_take_recycle,
    },
    Case {
      name: "vec_cache_take_recycle_wipe",
      expect_zero_alloc: true,
      build: build_vec_cache_wipe,
      run: run_vec_cache_take_recycle,
    },
  ];

  fn find_case(name: &str) -> &'static Case {
    CASES.iter().find(|c| c.name == name).unwrap_or_else(|| {
      eprintln!("unknown icount case: `{name}`");
      process::exit(2);
    })
  }

  fn check_cases() {
    for case in CASES {
      let fixture = (case.build)();
      let first = (case.run)(&fixture);
      let second = (case.run)(&fixture);
      if first == 0 || first != second {
        eprintln!(
          "icount check failed for `{}`: checksums ({first:#x}, {second:#x}) must be deterministic and non-zero",
          case.name
        );
        process::exit(1);
      }
    }
    println!("icount check ok ({} cases)", CASES.len());
  }

  fn check_alloc_cases() {
    let _ = measure_alloc(|| 0);
    let mut observed_alloc = false;

    for case in CASES {
      let fixture = (case.build)();
      for _ in 0..WARMUP_ITERS {
        black_box((case.run)(black_box(&fixture)));
      }
      let (sum1, stats1) = measure_alloc(|| (case.run)(black_box(&fixture)));
      let (sum2, stats2) = measure_alloc(|| (case.run)(black_box(&fixture)));
      if sum1 == 0 || sum1 != sum2 {
        eprintln!(
          "icount alloc check failed for `{}`: checksum ({sum1:#x}, {sum2:#x}) must be deterministic and non-zero",
          case.name
        );
        process::exit(1);
      }
      if stats1 != stats2 {
        eprintln!(
          "icount alloc check failed for `{}`: non-deterministic allocations ({stats1:?} vs {stats2:?})",
          case.name
        );
        process::exit(1);
      }
      if stats1.peak_bytes > stats1.alloc_bytes {
        eprintln!(
          "icount alloc check failed for `{}`: peak_bytes ({}) > alloc_bytes ({})",
          case.name, stats1.peak_bytes, stats1.alloc_bytes
        );
        process::exit(1);
      }
      if case.expect_zero_alloc
        && (stats1.alloc_count != 0 || stats1.alloc_bytes != 0 || stats1.peak_bytes != 0)
      {
        eprintln!(
          "icount alloc check failed for `{}`: expected 0 global allocations, got {stats1:?}",
          case.name
        );
        process::exit(1);
      }
      if stats1.alloc_count > 0 {
        observed_alloc = true;
      }
    }
    if !observed_alloc {
      eprintln!("icount alloc check failed: no benchmark case recorded any heap allocation");
      process::exit(1);
    }
    println!("icount alloc check ok ({} cases)", CASES.len());
  }

  fn emit_alloc_json(selected: Option<&str>) {
    let _ = measure_alloc(|| 0);
    let targets: Vec<&'static Case> = match selected {
      Some(name) => vec![find_case(name)],
      None => CASES.iter().collect(),
    };
    println!("{{");
    println!("  \"cases\": {{");
    for (idx, case) in targets.iter().enumerate() {
      let fixture = (case.build)();
      for _ in 0..WARMUP_ITERS {
        black_box((case.run)(black_box(&fixture)));
      }
      let (_, stats) = measure_alloc(|| (case.run)(black_box(&fixture)));
      let comma = if idx + 1 < targets.len() { "," } else { "" };
      println!(
        "    \"{}\": {{\"alloc_count\": {}, \"alloc_bytes\": {}, \"peak_bytes\": {}}}{comma}",
        case.name, stats.alloc_count, stats.alloc_bytes, stats.peak_bytes
      );
    }
    println!("  }}");
    println!("}}");
  }

  fn run_counted(name: &str, iters: usize) {
    let case = find_case(name);
    let fixture = (case.build)();
    for _ in 0..WARMUP_ITERS {
      black_box((case.run)(black_box(&fixture)));
    }
    let mut checksum = 0u64;
    for _ in 0..iters {
      checksum = checksum.wrapping_add(black_box((case.run)(black_box(&fixture))));
    }
    black_box(checksum);
    println!("{name} {iters:08} {checksum:016x}");
  }

  fn usage() -> ! {
    eprintln!(
      "usage: icount --list | --check | --alloc [--check | <case>] | <case> <iters> | --only <case> --iterations <iters>"
    );
    process::exit(2);
  }

  pub(super) fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
      check_cases();
      return;
    }

    let mut list = false;
    let mut check = false;
    let mut alloc = false;
    let mut only: Option<String> = None;
    let mut iterations: Option<usize> = None;
    let mut positional: Vec<String> = Vec::new();

    let mut idx = 0;
    while idx < args.len() {
      match args[idx].as_str() {
        "--list" => {
          list = true;
          idx += 1;
        }
        "--check" | "--test" | "--verify" => {
          check = true;
          idx += 1;
        }
        "--alloc" => {
          alloc = true;
          idx += 1;
        }
        "--only" => {
          idx += 1;
          if idx >= args.len() {
            usage();
          }
          only = Some(args[idx].clone());
          idx += 1;
        }
        "--iterations" => {
          idx += 1;
          if idx >= args.len() {
            usage();
          }
          iterations = Some(args[idx].parse::<usize>().unwrap_or_else(|_| usage()));
          idx += 1;
        }
        "--bench" | "--quick" => {
          idx += 1;
        }
        flag if flag.starts_with('-') => usage(),
        value => {
          positional.push(value.to_owned());
          idx += 1;
        }
      }
    }

    if list {
      if check || alloc || only.is_some() || iterations.is_some() || !positional.is_empty() {
        usage();
      }
      for case in CASES {
        println!("{}", case.name);
      }
      return;
    }

    if alloc {
      if iterations.is_some() {
        usage();
      }
      if check {
        if only.is_some() || !positional.is_empty() {
          usage();
        }
        check_alloc_cases();
        return;
      }
      let selected = match (only.as_deref(), positional.as_slice()) {
        (Some(name), []) => Some(name),
        (None, [name]) => Some(name.as_str()),
        (None, []) => None,
        _ => usage(),
      };
      emit_alloc_json(selected);
      return;
    }

    if check {
      if only.is_some() || iterations.is_some() || !positional.is_empty() {
        usage();
      }
      check_cases();
      return;
    }

    if only.is_none() && iterations.is_none() && positional.is_empty() {
      check_cases();
      return;
    }

    let (case_name, iters) = match (only, iterations, positional.as_slice()) {
      (Some(name), Some(n), []) => (name, n),
      (None, None, [name, n_str]) => {
        let n = n_str.parse::<usize>().unwrap_or_else(|_| usage());
        (name.clone(), n)
      }
      _ => usage(),
    };

    if iters == 0 {
      eprintln!("iterations must be positive");
      process::exit(2);
    }

    run_counted(&case_name, iters);
  }
}

#[cfg(not(miri))]
fn main() {
  driver::main();
}

#[cfg(miri)]
fn main() {}
