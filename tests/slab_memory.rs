//! What a pool takes from the system, and what it gives back: the footprint,
//! the prefault, the lock, the trim and the guard page, each against what the
//! allocator counted and what Linux says of this process in `/proc/self`.
//!
//! The cases that need mapped arenas are in `mapped`, and exist where the pool
//! maps them. The others run everywhere.
#![cfg(any(feature = "std", feature = "alloc"))]

#[allow(dead_code)]
#[path = "support/counting.rs"]
mod counting;

use counting::{Counting, measure_bytes};
use memslab::{BuildError, ClassSpec, LocalSlabPool, PoolConfig};

#[global_allocator]
static A: Counting = Counting;

/// Whether the pool maps its arenas in this build.
const MAPPED: bool = cfg!(all(
  feature = "std",
  target_os = "linux",
  not(miri),
  not(memslab_heap_arenas)
));

/// The bytes of a fresh pool's arenas that the allocator did not see: from the
/// start of each arena to the end of the mapping it lies in.
#[cfg(all(
  feature = "std",
  target_os = "linux",
  not(miri),
  not(memslab_heap_arenas)
))]
fn mapped_bytes(pool: &LocalSlabPool) -> usize {
  mapped::arenas(pool)
    .iter()
    .map(|arena| arena.end - arena.start)
    .sum()
}

/// The allocator saw all of them.
#[cfg(not(all(
  feature = "std",
  target_os = "linux",
  not(miri),
  not(memslab_heap_arenas)
)))]
fn mapped_bytes(_: &LocalSlabPool) -> usize {
  0
}

/// The footprint is what the allocator hands out while the pool is built, and
/// what the kernel maps. Later nothing is added, and the pool's end frees it.
#[test]
fn footprint_is_every_byte_that_a_pool_takes() {
  for classes in [
    &[ClassSpec::new(4096, 1)][..],
    &[ClassSpec::new(4096, 5), ClassSpec::new(12 << 10, 7)],
    &[
      ClassSpec::at_least(1, 300),
      ClassSpec::at_least(5000, 2),
      ClassSpec::new(1 << 20, 1),
    ],
  ] {
    let config = PoolConfig::new()
      .with_classes(classes)
      .resolve()
      .expect("the classes resolve");
    let (pool, allocated) = measure_bytes(|| LocalSlabPool::from_resolved(&config));
    let pool = pool.expect("the pool builds");
    let taken = usize::try_from(allocated).unwrap() + mapped_bytes(&pool);
    assert_eq!(config.footprint(), taken, "{classes:?}");

    let ((), later) = measure_bytes(|| {
      for (class, _) in pool.classes() {
        let mut lease = pool.checkout_slot(class).expect("a slot is free");
        lease.extend_from_slice(b"used").unwrap();
      }
      pool.trim(0);
    });
    assert_eq!(later, 0, "{classes:?}");

    let ((), freed) = measure_bytes(|| drop(pool));
    assert_eq!(freed, -allocated, "{classes:?}");
  }
}

/// Where arenas cannot be locked, the pool says so when it is built, by either
/// constructor. The configuration itself resolves anywhere.
#[test]
fn a_lock_is_had_or_is_an_error() {
  let config = PoolConfig::new()
    .with_classes(&[ClassSpec::new(4096, 2)])
    .with_lock(true);
  let resolved = config.resolve().expect("a lock is not checked here");
  for built in [
    LocalSlabPool::new(config),
    LocalSlabPool::from_resolved(&resolved),
  ] {
    let refused = (!MAPPED).then_some(BuildError::LockUnsupported);
    assert_eq!(built.err(), refused);
  }
}

/// A prefaulted pool is a pool like any other, wherever its memory is from.
#[test]
fn a_prefaulted_pool_serves() {
  let config = PoolConfig::new()
    .with_classes(&[ClassSpec::new(4096, 2), ClassSpec::new(20 << 10, 2)])
    .with_prefault(true);
  let pool = LocalSlabPool::new(config).unwrap();
  let mut lease = pool.checkout(5000).unwrap();
  assert!(!lease.is_heap());
  lease.extend_from_slice(&[7; 5000]).unwrap();
  assert_eq!(lease.data(), &[7; 5000]);
}

#[cfg(all(
  feature = "std",
  target_os = "linux",
  not(miri),
  not(memslab_heap_arenas)
))]
mod mapped {
  use std::{
    fs::{self, File},
    os::unix::fs::FileExt,
  };

  use memslab::{ClassSpec, LocalSlabPool, PoolConfig, SlabLease, Trimmed};

  /// One line of `/proc/self/maps`.
  #[derive(Clone, Debug)]
  pub struct Mapping {
    pub start: usize,
    pub end: usize,
    /// `rw-p`, or `---p` for no access.
    pub access: String,
  }

  impl Mapping {
    /// The mapping that a line of `maps`, or a heading of `smaps`, describes.
    fn parse(line: &str) -> Option<Mapping> {
      let mut fields = line.split_ascii_whitespace();
      let (start, end) = fields.next()?.split_once('-')?;
      Some(Mapping {
        start: usize::from_str_radix(start, 16).ok()?,
        end: usize::from_str_radix(end, 16).ok()?,
        access: fields.next()?.to_owned(),
      })
    }

    fn holds(&self, address: usize) -> bool {
      (self.start..self.end).contains(&address)
    }
  }

  /// The mapping at `address`.
  fn mapping_at(address: usize) -> Mapping {
    let maps = fs::read_to_string("/proc/self/maps").unwrap();
    maps
      .lines()
      .filter_map(Mapping::parse)
      .find(|mapping| mapping.holds(address))
      .expect("the address is mapped")
  }

  /// The arenas of a pool that is not in use: each from its first slot to the
  /// end of the mapping that holds it, which is where its guard page starts.
  pub fn arenas(pool: &LocalSlabPool) -> Vec<Mapping> {
    pool
      .classes()
      .map(|(class, _)| {
        let first = pool.checkout_slot(class).expect("no slot is out");
        assert_eq!(first.slot().map(|(_, id)| id.get()), Some(0));
        let start = first.as_ptr().addr();
        Mapping {
          start,
          ..mapping_at(start)
        }
      })
      .collect()
  }

  /// Whether each page of `arena` holds memory, resident or swapped out: bits
  /// 63 and 62 of its entry in `/proc/self/pagemap`.
  fn held(arena: &Mapping, page: usize) -> Vec<bool> {
    let mut entries = vec![0_u8; (arena.end - arena.start) / page * 8];
    let offset = (arena.start / page * 8) as u64;
    let pagemap = File::open("/proc/self/pagemap").unwrap();
    pagemap.read_exact_at(&mut entries, offset).unwrap();
    let (entries, _) = entries.as_chunks::<8>();
    entries
      .iter()
      .map(|&entry| u64::from_ne_bytes(entry) >> 62 != 0)
      .collect()
  }

  /// The line of `/proc/self/smaps` that starts with `field`, for the mapping
  /// at `address`.
  fn smaps_line(address: usize, field: &str) -> String {
    let smaps = fs::read_to_string("/proc/self/smaps").unwrap();
    smaps
      .lines()
      .skip_while(|line| !Mapping::parse(line).is_some_and(|mapping| mapping.holds(address)))
      .find(|line| line.starts_with(field))
      .expect("the kernel reports the field")
      .to_owned()
  }

  /// A field of `/proc/self/status`: its first word after the name.
  #[cfg(not(memslab_msan))]
  fn status(field: &str) -> String {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|line| line.starts_with(field));
    let line = line.expect("the kernel reports the field");
    line.split_ascii_whitespace().nth(1).unwrap().to_owned()
  }

  fn pool(config: PoolConfig, classes: &[ClassSpec]) -> LocalSlabPool {
    LocalSlabPool::new(config.with_classes(classes)).unwrap()
  }

  /// One arena, one mapping, and a page without access right behind it, at
  /// each alignment.
  #[test]
  fn an_arena_is_a_mapping_with_a_guard_page() {
    for slot_align in [4 << 10, 64 << 10, 2 << 20] {
      let config = PoolConfig::new().with_slot_align(slot_align);
      let pool = pool(config, &[ClassSpec::at_least(1, 3)]);
      let page = PoolConfig::new().resolve().unwrap().arena_align();
      let arena = &arenas(&pool)[0];
      assert!(arena.start.is_multiple_of(slot_align));
      assert_eq!(arena.access, "rw-p");
      let len = (3 * slot_align).next_multiple_of(page);
      assert_eq!(arena.end - arena.start, len, "slot alignment {slot_align}");
      let guard = mapping_at(arena.end);
      assert_eq!((guard.start, &*guard.access), (arena.end, "---p"));
      assert!(guard.end - guard.start >= page);
    }
  }

  /// A slot alignment of 1 GiB reserves nearly 2 GiB for an arena of 1 GiB.
  /// What is not the arena goes at once, and the rest goes with the pool. The
  /// margin is for what other tests map meanwhile. Not under MSan or memcheck,
  /// which would write gigabytes of marks for it.
  #[cfg(not(any(memslab_msan, memslab_memcheck)))]
  #[test]
  fn no_surplus_stays_mapped() {
    const GIB: i64 = 1 << 30;
    let size = || status("VmSize:").parse::<i64>().unwrap() << 10;
    let before = size();
    let config = PoolConfig::new().with_slot_align(1 << 30);
    let pool = pool(config, &[ClassSpec::at_least(1, 1)]);
    let with_pool = size() - before;
    assert!(
      (GIB / 4 * 3..GIB / 4 * 7).contains(&with_pool),
      "{with_pool}"
    );
    drop(pool);
    let after = size() - before;
    assert!((-GIB / 4..GIB / 4 * 3).contains(&after), "{after}");
  }

  /// Without the prefault nothing is touched before a lease writes, and with it
  /// every page is there from the start.
  #[test]
  fn prefault_brings_in_every_page() {
    for prefault in [false, true] {
      let config = PoolConfig::new().with_prefault(prefault);
      let pool = pool(
        config,
        &[ClassSpec::new(4096, 9), ClassSpec::new(20 << 10, 3)],
      );
      for arena in arenas(&pool) {
        let held = held(&arena, pool.arena_align());
        assert!(
          held.iter().all(|&held| held == prefault),
          "{prefault}: {held:?}"
        );
      }
    }
  }

  /// A locked arena is in memory from the start, and a trim leaves it there.
  #[test]
  fn a_locked_pool_is_in_memory_and_stays_there() {
    let config = PoolConfig::new().with_lock(true);
    let pool = pool(config, &[ClassSpec::new(4096, 4), ClassSpec::new(8192, 2)]);
    assert_eq!(pool.trim(0), Trimmed::default());
    for arena in arenas(&pool) {
      let flags = smaps_line(arena.start, "VmFlags:");
      assert!(
        flags.split_ascii_whitespace().any(|flag| flag == "lo"),
        "{flags}"
      );
      assert!(held(&arena, pool.arena_align()).iter().all(|&held| held));
    }
  }

  /// Every slot is full, some come back, and the pool is trimmed. The pages
  /// that go are those of the definition: every byte of them belongs to a slot
  /// that came back, and not among the `keep` last ones. The leases that are
  /// out have every byte, and the memory of the process is less by what `trim`
  /// says.
  #[test]
  fn a_trim_takes_the_free_pages_and_no_other() {
    for keep in [0_u16, 1, 4] {
      let classes = [
        ClassSpec::new(4 << 10, 50),
        ClassSpec::new(12 << 10, 20),
        ClassSpec::new(64 << 10, 6),
      ];
      let pool = pool(PoolConfig::new(), &classes);
      let page = pool.arena_align();
      let arenas = arenas(&pool);
      let mut out: Vec<(SlabLease, u8)> = Vec::new();
      let mut chosen: Vec<Vec<usize>> = Vec::new();
      for (class, spec) in pool.classes() {
        let slots = usize::from(spec.slots());
        let mut leases: Vec<Option<SlabLease>> = Vec::new();
        for id in 0..slots {
          let mut lease = pool.checkout_slot(class).unwrap();
          let full = vec![id as u8 + 1; lease.capacity()];
          lease.extend_from_slice(&full).unwrap();
          leases.push(Some(lease));
        }
        // Two of three come back, in an order that is not theirs. No count of
        // slots is a multiple of 11.
        let back: Vec<usize> = (0..slots)
          .map(|k| (k * 11 + 5) % slots)
          .filter(|id| id % 3 != 1)
          .collect();
        for &id in &back {
          drop(leases[id].take());
        }
        chosen.push(back[..back.len().saturating_sub(usize::from(keep))].to_vec());
        for (id, lease) in leases.into_iter().enumerate() {
          out.extend(lease.map(|lease| (lease, id as u8 + 1)));
        }
      }
      let before: Vec<Vec<bool>> = arenas.iter().map(|arena| held(arena, page)).collect();
      assert!(
        before.iter().flatten().all(|&held| held),
        "every slot is full"
      );

      let trimmed = pool.trim(keep);

      let mut gone = 0;
      for ((arena, chosen), spec) in arenas.iter().zip(&chosen).zip(&classes) {
        let size = spec.slot_size() as usize;
        let goes = |start: usize| {
          (start..start + page)
            .step_by(4096)
            .all(|byte| chosen.contains(&(byte / size)))
        };
        for (index, held) in held(arena, page).into_iter().enumerate() {
          assert_eq!(
            held,
            !goes(index * page),
            "{spec:?}, page {index}, keep {keep}"
          );
          gone += usize::from(!held);
        }
      }
      assert_eq!(trimmed.bytes(), gone * page);
      // On pages of 4 KiB every slot is whole pages, so none is lost to an edge.
      if page == 4096 {
        let slots: usize = chosen.iter().map(Vec::len).sum();
        assert_eq!(trimmed.slots() as usize, slots);
      }
      for (lease, byte) in &out {
        assert!(lease.data().iter().all(|found| found == byte), "{lease:?}");
      }
      // What went back can be used again.
      let mut again = Vec::new();
      for (class, _) in pool.classes() {
        while let Some(mut lease) = pool.checkout_slot(class) {
          let full = vec![0xA5; lease.capacity()];
          lease.extend_from_slice(&full).unwrap();
          again.push(lease);
        }
      }
      assert!(
        again
          .iter()
          .all(|lease| lease.data().iter().all(|&byte| byte == 0xA5))
      );
      for (lease, byte) in &out {
        assert!(lease.data().iter().all(|found| found == byte), "{lease:?}");
      }
    }
  }

  /// The cases that end a process or change its limits, so each runs again in
  /// a child process, whose environment says that it is one. Not under MSan: a
  /// limit that rustix reads with a system call of its own is uninitialized
  /// memory to it.
  #[cfg(not(memslab_msan))]
  mod in_a_child {
    use std::{
      env,
      process::{Command, Output},
    };

    use memslab::{BuildError, ClassSpec, LocalSlabPool, PoolConfig};
    use rustix::process::{Resource, Rlimit, setrlimit};

    use super::status;

    /// Set in the environment of a child.
    const CHILD: &str = "MEMSLAB_TEST_CHILD";

    fn is_child() -> bool {
      env::var_os(CHILD).is_some()
    }

    /// Whether this process has CAP_IPC_LOCK, capability 14, which lifts the
    /// limit on locked memory.
    fn may_lock_anything() -> bool {
      let capabilities = u64::from_str_radix(&status("CapEff:"), 16).unwrap();
      (capabilities >> 14) & 1 == 1
    }

    /// Runs the test `name` of this module in a process of its own.
    fn run(name: &str) -> Output {
      Command::new(env::current_exe().unwrap())
        .args(["--exact", &format!("mapped::in_a_child::{name}")])
        .args(["--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .output()
        .unwrap()
    }

    /// What a child prints when it has seen the refusal and what follows it.
    const SEEN: &str = "refused, then served";

    /// Runs the test `name` in a child, which must get to its end.
    fn run_to_the_end(name: &str) {
      let output = run(name);
      let said = String::from_utf8_lossy(&output.stdout);
      assert!(said.contains(SEEN), "{output:?}");
      assert!(output.status.success(), "{output:?}");
    }

    /// Limits `resource` to `limit`, for good.
    fn limit_to(resource: Resource, limit: u64) {
      let both = Rlimit {
        current: Some(limit),
        maximum: Some(limit),
      };
      setrlimit(resource, both).unwrap();
    }

    /// The last slot ends where its arena does. Its last byte can be read, and
    /// the read of the next one never returns.
    #[test]
    fn a_read_past_the_last_slot_ends_the_process() {
      if !is_child() {
        let output = run("a_read_past_the_last_slot_ends_the_process");
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(said.contains("the last byte is 7"), "{output:?}");
        assert!(!said.contains("the byte past it"), "{output:?}");
        assert!(!output.status.success(), "{output:?}");
        return;
      }
      let classes = [ClassSpec::new(64 << 10, 2)];
      let pool = LocalSlabPool::new(PoolConfig::new().with_classes(&classes)).unwrap();
      let _first = pool.checkout(0).unwrap();
      let mut last = pool.checkout(0).unwrap();
      last.extend_from_slice(&[7; 64 << 10]).unwrap();
      let end = last.as_ptr().wrapping_add(last.capacity());
      // SAFETY: the last byte of the slot, which was written above.
      let inside = unsafe { end.wrapping_sub(1).read_volatile() };
      println!("the last byte is {inside}");
      // SAFETY: none. It is the defect that the guard page is there to stop.
      let outside = unsafe { end.read_volatile() };
      println!("the byte past it is {outside}");
    }

    /// The first arena fits the limit and the second does not. The error has
    /// the bytes of both and the limit, and the refused pool leaves nothing
    /// locked: one that takes the whole limit is built next.
    #[test]
    fn a_lock_past_the_limit_says_what_it_needs_and_what_is_allowed() {
      if !is_child() {
        if may_lock_anything() {
          eprintln!("not tested: no limit applies to this process");
          return;
        }
        return run_to_the_end("a_lock_past_the_limit_says_what_it_needs_and_what_is_allowed");
      }
      let limit = 128 << 10;
      limit_to(Resource::Memlock, limit);
      let config = PoolConfig::new().with_lock(true);
      let classes = [ClassSpec::new(64 << 10, 1), ClassSpec::new(128 << 10, 2)];
      match LocalSlabPool::new(config.with_classes(&classes)) {
        Err(BuildError::Lock(refused)) => {
          assert_eq!(refused.needed(), (64 << 10) + 2 * (128 << 10));
          assert_eq!(refused.allowed(), Some(limit));
        }
        other => panic!("wanted a refused lock, got {other:?}"),
      }
      let fits = config.with_classes(&[ClassSpec::new(64 << 10, 2)]);
      assert!(LocalSlabPool::new(fits).is_ok());
      // The refusal was due to the lock.
      let unlocked = config.with_lock(false).with_classes(&classes);
      assert!(LocalSlabPool::new(unlocked).is_ok());
      println!("{SEEN}");
    }

    /// The system reserves the addresses of an arena, and then refuses to make
    /// them memory: `RLIMIT_DATA` counts only what can be written. The pool is
    /// refused, its reservation goes, and a smaller pool is built next.
    #[test]
    fn an_arena_refused_half_way_leaves_nothing_mapped() {
      if !is_child() {
        return run_to_the_end("an_arena_refused_half_way_leaves_nothing_mapped");
      }
      let kib = |field: &str| status(field).parse::<u64>().unwrap();
      limit_to(Resource::Data, (kib("VmData:") << 10) + (256 << 20));
      let before = kib("VmSize:");
      let arena = PoolConfig::new().with_classes(&[ClassSpec::new(1 << 30, 1)]);
      match LocalSlabPool::new(arena) {
        Err(BuildError::Alloc(fault)) => assert_eq!(fault.slot_size(), 1 << 30),
        other => panic!("wanted a refused arena, got {other:?}"),
      }
      let left = kib("VmSize:").saturating_sub(before);
      assert!(left < 512 << 10, "{left} KiB stayed mapped");
      assert!(LocalSlabPool::new(PoolConfig::new()).is_ok());
      println!("{SEEN}");
    }
  }
}
