//! The slab pool's allocation oracle: what `LocalSlabPool` and `SlabLease`
//! ask of the allocator, what a wiping heap-backed lease leaves in the block
//! it frees, and how each refuses an allocation that fails. An arena that the
//! pool maps itself is no business of the allocator: `ARENA` says how many
//! blocks an arena is.
//!
//! The counting allocator in `support/counting.rs` is this binary's global
//! allocator. Its counters and hooks are per thread, and every test runs on a
//! thread of its own. Every test resolves its configuration before it
//! measures, so the page-size query has run.
#![cfg(any(feature = "std", feature = "alloc"))]

#[path = "support/counting.rs"]
mod counting;

use counting::{Counting, Counts, measure};
use memslab::{
  BuildError, CheckoutError, ClassSpec, LocalSlabPool, PoolConfig, ResolvedConfig, SharedLease,
  SlabLease,
};

#[global_allocator]
static A: Counting = Counting;

/// The committed bytes whose fate the probe reads.
const SECRET: &[u8; 12] = b"SECRETSECRET";

/// The blocks that an arena's memory takes from the allocator: none where the
/// pool maps it.
const ARENA: u64 = if cfg!(all(
  feature = "std",
  target_os = "linux",
  not(miri),
  not(memslab_heap_arenas)
)) {
  0
} else {
  1
};

fn c(allocs: u64, deallocs: u64, reallocs: u64) -> Counts {
  Counts {
    allocs,
    deallocs,
    reallocs,
  }
}

fn resolved(classes: &[ClassSpec]) -> ResolvedConfig {
  PoolConfig::new()
    .with_classes(classes)
    .resolve()
    .expect("the classes resolve")
}

fn pool(classes: &[ClassSpec]) -> LocalSlabPool {
  LocalSlabPool::from_resolved(&resolved(classes)).expect("the pool builds")
}

fn wiping(classes: &[ClassSpec]) -> LocalSlabPool {
  let config = PoolConfig::new()
    .with_classes(classes)
    .with_zeroize_on_return(true)
    .resolve()
    .expect("the classes resolve");
  LocalSlabPool::from_resolved(&config).expect("the pool builds")
}

fn default_pool() -> LocalSlabPool {
  LocalSlabPool::from_resolved(&PoolConfig::new().resolve().expect("the default resolves"))
    .expect("the default pool builds")
}

/// `BuildError::Alloc`'s payload, as `(position, slot size, slots)`.
fn alloc_fault(refused: Result<LocalSlabPool, BuildError>) -> (usize, u32, u16) {
  match refused {
    Err(BuildError::Alloc(fault)) => (fault.position(), fault.slot_size(), fault.slots()),
    Err(other) => panic!("wanted an allocation failure, got {other}"),
    Ok(_) => panic!("wanted an allocation failure, got a pool"),
  }
}

/// `CheckoutError::Alloc`'s payload.
fn alloc_bytes(refused: CheckoutError) -> usize {
  match refused {
    CheckoutError::Alloc(failed) => failed.bytes(),
    other => panic!("wanted an allocation failure, got {other}"),
  }
}

/// Writes `SECRET` into the lease, four bytes by each of the three writers.
fn write_secret(lease: &mut SlabLease) {
  lease.extend_from_slice(&SECRET[..4]).unwrap();
  lease.spare_mut()[..4].write_copy_of_slice(&SECRET[4..8]);
  // SAFETY: the line above initialized the first four bytes of the spare.
  let committed = unsafe { lease.commit(4) };
  committed.unwrap();
  let filled = lease.fill_with(|spare| Ok::<_, ()>(spare[..4].write_copy_of_slice(&SECRET[8..])));
  assert_eq!(filled, Ok(4));
  assert_eq!(lease.data(), SECRET);
}

/// Arms the probe for the next block this thread frees: its first 12 bytes.
fn arm() {
  // SAFETY: every block the probe can catch in these tests is a lease's
  // buffer whose first 12 bytes were committed, `SECRET` or its wipe.
  unsafe { counting::arm_probe(SECRET.len()) };
}

/// The first 12 bytes of the block the armed probe caught.
fn probed() -> [u8; 12] {
  let probe = counting::take_probe().expect("the armed probe caught a freed block");
  let mut first = [0; 12];
  first.copy_from_slice(&probe[..12]);
  first
}

/// For each class its counts, its stack and its arena, and then the `Rc`.
#[test]
fn a_pool_takes_all_its_blocks_when_it_is_built() {
  let one = resolved(&[ClassSpec::new(4096, 2)]);
  let (pool, counts) = measure(|| LocalSlabPool::from_resolved(&one));
  assert_eq!(counts, c(3 + ARENA, 0, 0));
  drop(pool);
  let two = resolved(&[ClassSpec::new(4096, 2), ClassSpec::new(8192, 1)]);
  let (pool, counts) = measure(|| LocalSlabPool::from_resolved(&two));
  assert_eq!(counts, c(5 + 2 * ARENA, 0, 0));
  drop(pool);
}

#[test]
fn steady_state_cycles_allocate_nothing() {
  let pool = default_pool();
  let class = pool.class_for(100).unwrap();
  drop(pool.checkout(100).unwrap());
  let ((), counts) = measure(|| {
    for _ in 0..100 {
      drop(pool.checkout(100).unwrap());
    }
    for _ in 0..100 {
      drop(pool.checkout_class(class).unwrap());
    }
    for _ in 0..100 {
      drop(pool.checkout_slot(class).unwrap());
    }
  });
  assert_eq!(counts, Counts::default());
}

/// A trim sorts the free stack where it is, and a slot whose memory went back
/// serves as before.
#[test]
fn a_trim_allocates_nothing() {
  let pool = pool(&[ClassSpec::new(4096, 64)]);
  let mut held: Vec<SlabLease> = (0..50).map(|_| pool.checkout(100).unwrap()).collect();
  // Every other slot stays out, so there are many runs.
  let mut index = 0_usize;
  held.retain(|_| {
    index += 1;
    index.is_multiple_of(2)
  });
  let ((), counts) = measure(|| {
    pool.trim(1);
    pool.trim(0);
    let mut lease = pool.checkout(100).unwrap();
    lease.extend_from_slice(b"after").unwrap();
  });
  assert_eq!(counts, Counts::default());
  drop(held);
}

/// One message for many readers: no copy of it, and no block for them.
#[test]
fn sharing_allocates_nothing() {
  let pool = pool(&[ClassSpec::new(4096, 2)]);
  let class = pool.class_for(0).unwrap();
  let mut readers: Vec<SharedLease> = Vec::with_capacity(100);
  let ((), counts) = measure(|| {
    for round in 0..10 {
      let mut lease = pool.checkout_slot(class).unwrap();
      lease.extend_from_slice(&[round; 1000]).unwrap();
      let message = lease.into_shared().unwrap();
      readers.extend((0..100).map(|_| message.clone()));
      drop(message);
      assert!(readers.iter().all(|reader| reader.data() == [round; 1000]));
      readers.clear();
    }
  });
  assert_eq!(counts, Counts::default());
  assert_eq!(pool.stats(class).unwrap().free(), 2);
}

/// `checkout_slot` on an empty class is nothing, not even a heap lease that
/// the fallback would allow.
#[test]
fn an_empty_class_allocates_nothing_for_checkout_slot() {
  let pool = pool(&[ClassSpec::new(4096, 1)]);
  let class = pool.class_for(0).unwrap();
  let held = pool.checkout_slot(class).unwrap();
  let (none, counts) = measure(|| pool.checkout_slot(class));
  assert!(none.is_none());
  assert_eq!(counts, Counts::default());
  drop(held);
}

#[test]
fn oversize_fallback_is_one_alloc_one_free() {
  let pool = default_pool();
  let ((), counts) = measure(|| {
    let lease = pool.checkout(300_000).unwrap();
    assert!(lease.is_heap());
    drop(lease);
  });
  assert_eq!(counts, c(1, 1, 0));
}

#[test]
fn exhaustion_fallback_is_one_alloc_one_free() {
  let pool = pool(&[ClassSpec::new(4096, 1)]);
  let class = pool.class_for(0).unwrap();
  let held = pool.checkout_class(class).unwrap();
  let ((), counts) = measure(|| {
    let lease = pool.checkout_class(class).unwrap();
    assert!(lease.is_heap());
    drop(lease);
  });
  assert_eq!(counts, c(1, 1, 0));
  drop(held);
}

#[test]
fn heap_backed_into_vec_allocates_nothing() {
  let pool = default_pool();
  let mut lease = pool.checkout(300_000).unwrap();
  lease.extend_from_slice(b"hello").unwrap();
  let (handed_over, counts) = measure(|| lease.into_vec());
  assert_eq!(counts, Counts::default());
  assert_eq!(handed_over.unwrap(), b"hello");
}

#[test]
fn to_vec_is_one_allocation() {
  let pool = default_pool();
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(b"abc").unwrap();
  let (copy, counts) = measure(|| lease.to_vec());
  assert_eq!(counts, c(1, 0, 0));
  assert_eq!(copy.unwrap(), b"abc");
}

#[test]
fn relocate_allocates_by_destination() {
  let pool = default_pool();
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(b"data").unwrap();
  // In place: it has the room.
  let (lease, counts) = measure(|| lease.relocate(100).unwrap());
  assert_eq!(counts, Counts::default());
  // Slab to slab: class 0 to class 1.
  let (lease, counts) = measure(|| lease.relocate(5000).unwrap());
  assert_eq!(counts, Counts::default());
  assert!(!lease.is_heap());
  // Slab to heap: one allocation; the slot returns without a free.
  let (lease, counts) = measure(|| lease.relocate(300_000).unwrap());
  assert_eq!(counts, c(1, 0, 0));
  assert!(lease.is_heap());
  // Heap to heap: the new buffer, then the old one's free.
  let (lease, counts) = measure(|| lease.relocate(400_000).unwrap());
  assert_eq!(counts, c(1, 1, 0));
  assert_eq!(lease.data(), b"data");
}

#[test]
fn arenas_are_freed_exactly_when_the_last_handle_or_lease_drops() {
  let pool = pool(&[ClassSpec::new(4096, 2)]);
  let lease = pool.checkout(0).unwrap();
  let clone = pool.clone();
  let ((), counts) = measure(|| {
    drop(pool);
    drop(clone);
  });
  assert_eq!(counts, Counts::default());
  // The last `Rc`: the arena, its free stack, its counts and the `Rc`'s block.
  let ((), counts) = measure(|| drop(lease));
  assert_eq!(counts, c(0, 3 + ARENA, 0));
}

/// Whichever block of a pool of two classes is refused, the pool names the class
/// that it was for, and frees every block that it had.
#[test]
fn a_refused_block_frees_what_the_build_made() {
  let two = resolved(&[ClassSpec::new(4096, 2), ClassSpec::new(8192, 1)]);
  // For each class its counts, its stack and its arena.
  let of_a_class = 2 + ARENA;
  for refused in 0..2 * of_a_class {
    counting::fail_nth_alloc(refused as u32);
    let (pool, counts) = measure(|| LocalSlabPool::from_resolved(&two));
    let class = [(0, 4096, 2), (1, 8192, 1)][usize::from(refused >= of_a_class)];
    assert_eq!(alloc_fault(pool), class, "block {refused}");
    assert_eq!(counts, c(refused, refused, 0), "block {refused}");
  }
}

/// The same, where the system refuses. The second arena takes nearly 128 TiB,
/// which is all that x86_64 Linux gives a process, the program included.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn a_refused_mapping_frees_what_the_build_made() {
  if ARENA == 1 {
    return;
  }
  let config = resolved(&[ClassSpec::new(4096, 2), ClassSpec::new(0xFFFF_F000, 32_768)]);
  let (refused, counts) = measure(|| LocalSlabPool::from_resolved(&config));
  assert_eq!(alloc_fault(refused), (1, 0xFFFF_F000, 32_768));
  assert_eq!(counts, c(4, 4, 0));
}

#[test]
fn a_failed_heap_fallback_is_alloc_and_counts_nothing() {
  let pool = pool(&[ClassSpec::new(4096, 1)]);
  let class = pool.class_for(0).unwrap();
  let held = pool.checkout_class(class).unwrap();
  counting::fail_next_alloc();
  let refused = pool.checkout_class(class).unwrap_err();
  assert_eq!(alloc_bytes(refused), 4096);
  assert_eq!(pool.stats(class).unwrap().fallbacks(), 0);
  counting::fail_next_alloc();
  let refused = pool.checkout(300_000).unwrap_err();
  assert_eq!(alloc_bytes(refused), 300_000);
  assert_eq!(pool.oversize_fallbacks(), 0);
  // Each refusal was due: with the allocator willing, both are served.
  assert!(pool.checkout_class(class).unwrap().is_heap());
  assert!(pool.checkout(300_000).unwrap().is_heap());
  drop(held);
}

#[test]
fn a_failed_relocation_returns_the_lease_untouched() {
  let pool = default_pool();
  let mut lease = pool.checkout(0).unwrap();
  lease.extend_from_slice(b"hello").unwrap();
  let (slot, capacity) = (lease.slot(), lease.capacity());
  counting::fail_next_alloc();
  let refused = lease.relocate(300_000).unwrap_err();
  assert_eq!(alloc_bytes(refused.error()), 300_000);
  let lease = refused.into_lease();
  assert_eq!(lease.data(), b"hello");
  assert_eq!((lease.slot(), lease.capacity()), (slot, capacity));
}

#[test]
fn heap_backed_lease_wipes_before_its_free() {
  for zeroize in [true, false] {
    let classes = [ClassSpec::new(4096, 1)];
    let pool = if zeroize {
      wiping(&classes)
    } else {
      pool(&classes)
    };
    let class = pool.class_for(0).unwrap();
    let held = pool.checkout_class(class).unwrap();
    let mut lease = pool.checkout_class(class).unwrap();
    assert!(lease.is_heap());
    write_secret(&mut lease);
    arm();
    drop(lease);
    let want = if zeroize { [0; 12] } else { *SECRET };
    assert_eq!(probed(), want, "zeroize: {zeroize}");
    drop(held);
  }
}

#[test]
fn relocate_from_heap_to_slab_wipes_the_old_buffer() {
  let pool = wiping(&[ClassSpec::new(4096, 1), ClassSpec::new(8192, 1)]);
  let class = pool.class_for(0).unwrap();
  let held = pool.checkout_class(class).unwrap();
  let mut lease = pool.checkout_class(class).unwrap();
  assert!(lease.is_heap());
  write_secret(&mut lease);
  arm();
  let lease = lease.relocate(8000).unwrap();
  assert_eq!(lease.slot().map(|(class, _)| class.index()), Some(1));
  assert_eq!(probed(), [0; 12]);
  assert_eq!(lease.data(), SECRET);
  drop(held);
}

#[test]
fn to_vec_refusal_reports_alloc_and_keeps_the_lease() {
  let pool = pool(&[ClassSpec::new(4096, 1)]);
  let mut slab = pool.checkout(0).unwrap();
  let (empty, counts) = measure(|| slab.to_vec().unwrap());
  assert!(empty.is_empty());
  assert_eq!(counts, Counts::default());

  slab.extend_from_slice(SECRET).unwrap();
  let slot = slab.slot();
  counting::fail_next_alloc();
  let refused = slab.to_vec().unwrap_err();
  assert_eq!(alloc_bytes(refused), SECRET.len());
  assert_eq!((slab.slot(), slab.data()), (slot, &SECRET[..]));

  let mut heap = pool.checkout(0).unwrap();
  assert!(heap.is_heap());
  heap.extend_from_slice(SECRET).unwrap();
  counting::fail_next_alloc();
  let refused = heap.to_vec().unwrap_err();
  assert_eq!(alloc_bytes(refused), SECRET.len());
  assert_eq!(heap.data(), SECRET);
  drop((heap, slab));
}

#[test]
fn relocate_wipes_heap_to_heap_and_compacting_keeps_wipe_bound() {
  let pool = wiping(&[ClassSpec::new(4096, 1)]);
  let held = pool.checkout(0).unwrap();

  let mut lease = pool.checkout(0).unwrap();
  assert!(lease.is_heap());
  write_secret(&mut lease);
  arm();
  let moved = lease.relocate(10_000).unwrap();
  assert!(moved.is_heap());
  assert_eq!(probed(), [0; 12]);
  assert_eq!(moved.data(), SECRET);
  drop(moved);

  let mut lease = pool.checkout(0).unwrap();
  assert!(lease.is_heap());
  write_secret(&mut lease);
  lease.consume(6).unwrap();
  let moved = lease.relocate(10).unwrap();
  assert_eq!(moved.data(), b"SECRET");
  arm();
  drop(moved);
  assert_eq!(probed(), [0; 12]);
  drop(held);
}
