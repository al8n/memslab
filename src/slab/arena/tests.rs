use core::cell::Cell;
use std::vec::Vec;

use super::{Arena, Arenas, Residency, Slot, memory};
use crate::{BuildError, ClassFault, ClassSpec, PoolConfig, ResolvedConfig, SizeClass, SlotId};

/// An arena of `slots` slots of `slot_size` bytes, at 4096, as class 0.
fn arena(slot_size: u32, slots: u16) -> Arena {
  Arena::new(slot_size, slots, 4096, 0, Residency::default()).unwrap()
}

#[test]
fn new_refuses_zero_size_and_zero_slots() {
  assert_eq!(
    Arena::new(0, 1, 4096, 0, Residency::default()).err(),
    Some(BuildError::SlotSize(ClassFault::new(0, 0, 1)))
  );
  assert_eq!(
    Arena::new(4096, 0, 4096, 3, Residency::default()).err(),
    Some(BuildError::SlotCount(ClassFault::new(3, 4096, 0)))
  );
  // Each refusal was due: the same class with the field corrected builds.
  assert!(Arena::new(4096, 1, 4096, 0, Residency::default()).is_ok());
}

#[test]
fn new_refuses_a_layout_it_cannot_make() {
  assert_eq!(
    Arena::new(4096, 1, 3, 0, Residency::default()).err(),
    Some(BuildError::ArenaTooLarge(ClassFault::new(0, 4096, 1)))
  );
  assert!(matches!(
    Arena::new(4096, 1, 0, 0, Residency::default()),
    Err(BuildError::ArenaTooLarge(_))
  ));
  #[cfg(target_pointer_width = "32")]
  assert!(matches!(
    Arena::new(1 << 20, 4096, 4096, 0, Residency::default()),
    Err(BuildError::ArenaTooLarge(_))
  ));
  // Each refusal was due: the same class at a power-of-two alignment builds.
  assert!(Arena::new(4096, 1, 4096, 0, Residency::default()).is_ok());
}

#[test]
fn pops_start_at_slot_zero_and_count_up() {
  let a = arena(4096, 4);
  let mut out = Vec::new();
  for k in 0..4 {
    assert_eq!(a.free(), 4 - k);
    let slot = a.pop().unwrap();
    assert_eq!(slot.id(), SlotId::new(k));
    out.push(slot);
  }
  assert_eq!(a.free(), 0);
  assert!(a.pop().is_none());
  for slot in out {
    a.push(slot);
  }
  assert_eq!(a.free(), 4);
}

#[test]
fn reuse_is_lifo() {
  let a = arena(4096, 4);
  let s0 = a.pop().unwrap();
  let s1 = a.pop().unwrap();
  let s2 = a.pop().unwrap();
  assert_eq!(
    (s0.id(), s1.id(), s2.id()),
    (SlotId::new(0), SlotId::new(1), SlotId::new(2))
  );
  a.push(s1);
  let s1 = a.pop().unwrap();
  assert_eq!(s1.id(), SlotId::new(1));
  a.push(s2);
  a.push(s0);
  let first = a.pop().unwrap();
  let second = a.pop().unwrap();
  assert_eq!(first.id(), SlotId::new(0));
  assert_eq!(second.id(), SlotId::new(2));
  a.push(s1);
  a.push(first);
  a.push(second);
  assert_eq!(a.free(), 4);
}

#[test]
fn slot_addresses_are_base_plus_id_times_size() {
  let a = arena(4096, 4);
  let base = a.memory.base().addr().get();
  let out: Vec<Slot> = (0..4).map(|_| a.pop().unwrap()).collect();
  for (k, slot) in out.iter().enumerate() {
    let addr = slot.ptr().addr().get();
    assert_eq!(addr, base + k * 4096);
    assert_eq!(addr % 4096, 0);
    assert_eq!(slot.len(), 4096);
  }
  for slot in out {
    a.push(slot);
  }
  assert_eq!(a.free(), 4);
}

#[test]
fn slot_matches_is_exact() {
  let a = arena(4096, 4);
  let base = a.memory.base().addr().get();
  assert!(a.slot_matches(base + 2 * 4096, 2));
  assert!(!a.slot_matches(base + 2 * 4096 + 1, 2));
  assert!(!a.slot_matches(base + 2 * 4096 - 1, 2));
  assert!(!a.slot_matches(base + 3 * 4096, 2));
  // Id 4 at the address the formula gives it: outside a 4-slot arena.
  assert!(!a.slot_matches(base + 4 * 4096, 4));
}

/// I4: the free stack has one cell per slot, whatever the arena's shape, up
/// to the largest a `u16` counts.
#[test]
fn the_stack_has_one_cell_per_slot() {
  for (slot_size, slots) in [(4096, 1), (4096, 2), (4096, 256), (1, u16::MAX)] {
    let a = arena(slot_size, slots);
    assert_eq!(a.free.len(), usize::from(slots), "{slot_size} x {slots}");
    assert_eq!(a.free(), slots);
  }
}

/// `pop`'s one test at the largest stack: a full stack hands out id 0 from
/// index `u16::MAX - 1`, and an empty one, whose index wraps past every
/// slice, refuses and changes nothing.
#[test]
fn pop_at_the_largest_stack() {
  let a = arena(1, u16::MAX);
  let first = a.pop().unwrap();
  assert_eq!(first.id(), SlotId::new(0));
  assert_eq!(a.free(), u16::MAX - 1);
  a.push(first);
  assert_eq!(a.free(), u16::MAX);
  // Every id out, as far as the stack knows: set by hand, since popping them
  // all one by one is slow under miri.
  a.top.set(0);
  assert!(a.pop().is_none());
  assert_eq!(a.free(), 0);
  // Every id home again, so the arena is freed when it drops.
  a.top.set(u16::MAX);
  assert!(a.is_full());
}

/// `pop`'s index is `usize::from(top).wrapping_sub(1)`: on an empty stack it
/// is `usize::MAX`, not a `u16` that wrapped to 65 535. The stack here has
/// 65 536 cells, the most a `u16` `top` can index, so cell 65 535 exists and
/// holds a valid id; a `u16` subtraction would find it and hand out a slot.
#[test]
fn pop_on_an_empty_stack_refuses_at_full_width() {
  let mut a = arena(1, u16::MAX);
  // The 65 536th cell, which no real arena has: only a `u16`-wrapped index
  // can reach it.
  a.free.push(core::cell::Cell::new(0));
  assert_eq!(a.free.len(), 65_536);
  a.top.set(0);
  assert!(a.pop().is_none());
  assert!(a.pop().is_none());
  assert_eq!(a.free(), 0);
  // Every id home again, so the arena is freed when it drops.
  a.top.set(u16::MAX);
  assert!(a.is_full());
}

#[test]
fn push_refuses_a_slot_from_another_arena() {
  let x = arena(4096, 2);
  let y = arena(4096, 2);
  let y0 = y.pop().unwrap();
  let x0 = x.pop().unwrap();
  // `y` has room, so only the address test can refuse `x0`.
  y.push(x0);
  assert_eq!(y.free(), 1);
  y.push(y0);
  assert_eq!(y.free(), 2);
  // `x0` was `x`'s only `Slot` out, and it is gone: restore `x` by hand.
  x.top.set(x.slots);
  assert_eq!(x.free(), 2);
}

#[test]
fn push_refuses_an_id_outside_the_arena_at_its_formula_address() {
  let y = arena(4096, 2);
  let y0 = y.pop().unwrap();
  // Id 2 at `base + 2 * 4096`: the formula holds, so only `id < slots` can
  // refuse it.
  let forged = Slot {
    ptr: y.memory.base().map_addr(|a| a.saturating_add(2 * 4096)),
    len: 4096,
    id: SlotId::new(2),
  };
  y.push(forged);
  assert_eq!(y.free(), 1);
  y.push(y0);
  assert_eq!(y.free(), 2);
}

#[test]
fn push_refuses_into_a_full_stack() {
  let y = arena(4096, 2);
  // Id 0 at its true address: only the room test, which is the index test
  // (I4), can refuse it.
  let forged = Slot {
    ptr: y.memory.base(),
    len: 4096,
    id: SlotId::new(0),
  };
  y.push(forged);
  assert_eq!(y.free(), 2);
  let first = y.pop().unwrap();
  let second = y.pop().unwrap();
  assert_eq!(first.id(), SlotId::new(0));
  assert_eq!(second.id(), SlotId::new(1));
  assert!(y.pop().is_none());
  y.push(second);
  y.push(first);
  assert_eq!(y.free(), 2);
}

#[test]
fn the_stack_is_full_exactly_when_every_id_is_home() {
  let a = arena(4096, 2);
  assert!(a.is_full());
  let slot = a.pop().unwrap();
  assert!(!a.is_full());
  a.push(slot);
  assert!(a.is_full());
}

#[test]
fn arenas_build_every_class_and_pick_the_smallest_fit() {
  let config = PoolConfig::new().resolve_with_page(4096).unwrap();
  let arenas = Arenas::new(&config).unwrap();
  assert_eq!(
    arenas.get(SizeClass::new(3).unwrap()).unwrap().slot_size(),
    262_144
  );
  assert!(arenas.get(SizeClass::new(4).unwrap()).is_none());
  assert_eq!(arenas.specs(), config.classes());
  assert_eq!(arenas.arena_align(), config.arena_align());
  for (len, class) in [
    (0, Some(0)),
    (4096, Some(0)),
    (4097, Some(1)),
    (262_144, Some(3)),
    (262_145, None),
  ] {
    assert_eq!(
      arenas.class_for(len),
      class.and_then(SizeClass::new),
      "{len}"
    );
  }
}

/// The 4 KiB blocks of `slot`, each compared whole, which miri does fast.
fn blocks_of(slot: &Slot) -> impl Iterator<Item = &[u8]> {
  let len = usize::try_from(slot.len()).unwrap();
  // SAFETY: the slot is out, and every caller wrote all of it since the arena
  // was made. Only `slot` refers to it.
  let bytes = unsafe { core::slice::from_raw_parts(slot.ptr().as_ptr(), len) };
  bytes.chunks(4096)
}

/// Writes `byte` over all of `slot`.
fn fill(slot: &Slot, byte: u8) {
  let len = usize::try_from(slot.len()).unwrap();
  // SAFETY: the slot is out, and only `slot` refers to it.
  unsafe { slot.ptr().write_bytes(byte, len) };
}

/// Whether the 4 KiB block at `offset` of an arena goes back when the slots of
/// `chosen` do, from the definition: every byte of its page must belong to a
/// chosen slot.
fn goes_back(chosen: &[u16], slot_size: usize, slots: usize, page: usize, offset: usize) -> bool {
  let start = offset / page * page;
  (start..start + page).step_by(4096).all(|byte| {
    let id = byte / slot_size;
    id < slots && chosen.iter().any(|&chosen| usize::from(chosen) == id)
  })
}

/// Fills an arena, returns some slots, trims, and looks at every byte: a slot
/// that is out keeps all of it, and a free slot loses exactly the pages of the
/// definition. The page is the one the arena's memory has, which `align` sets
/// where the memory is the allocator's.
fn trim_case(slot_size: u32, slots: u16, align: usize, back: &[u16], keep: u16) {
  let case = std::format!("{slots} x {slot_size}, at {align}, back {back:?}, keep {keep}");
  let a = Arena::new(slot_size, slots, align, 0, Residency::default()).unwrap();
  let mut out: Vec<Option<Slot>> = (0..slots).map(|_| a.pop()).collect();
  // The byte that slot `id` is full of: never zero.
  let byte = |id: usize| (id % 255) as u8 + 1;
  for (id, slot) in out.iter().enumerate() {
    fill(slot.as_ref().unwrap(), byte(id));
  }
  for &id in back {
    a.push(out[usize::from(id)].take().unwrap());
  }

  let trimmed = a.trim(keep);

  for (id, slot) in out.iter().enumerate() {
    if let Some(slot) = slot {
      let kept = blocks_of(slot).all(|block| block == [byte(id); 4096]);
      assert!(kept, "{case}: slot {id}, which is out, lost bytes");
    }
  }
  // The ones that came back first go, and the `keep` last ones stay.
  let cold = back.len().saturating_sub(usize::from(keep));
  let mut chosen = back[..cold].to_vec();
  let (size, count) = (usize::try_from(slot_size).unwrap(), usize::from(slots));
  let gone =
    |offset: usize| memory::TRIMS && goes_back(&chosen, size, count, a.memory.page(), offset);
  let blocks = (0..size * count).step_by(4096);
  let whole = (0..count).filter(|id| (id * size..(id + 1) * size).step_by(4096).all(&gone));
  assert_eq!(
    (trimmed.bytes(), trimmed.slots() as usize),
    (
      blocks.filter(|&offset| gone(offset)).count() * 4096,
      whole.count()
    ),
    "{case}"
  );
  // The kept slots come out first, the last one returned ahead of the others,
  // and then the ones the trim went through, lowest id first.
  let mut order: Vec<u16> = back[cold..].iter().rev().copied().collect();
  let mut seen = Vec::new();
  while let Some(slot) = a.pop() {
    let id = usize::from(slot.id().get());
    for (index, block) in blocks_of(&slot).enumerate() {
      let want = if gone(id * size + index * 4096) {
        0
      } else {
        byte(id)
      };
      assert!(
        block == [want; 4096],
        "{case}: free slot {id}, block {index}"
      );
    }
    seen.push(slot.id().get());
    out[id] = Some(slot);
  }
  if memory::TRIMS {
    chosen.sort_unstable();
  } else {
    chosen.reverse();
  }
  order.append(&mut chosen);
  assert_eq!(seen, order, "{case}");
  for slot in out {
    a.push(slot.unwrap());
  }
  assert!(a.is_full());
}

/// Slots smaller than a page, equal to it, larger than it, and out of step
/// with it.
#[test]
fn trim_takes_whole_pages_of_free_slots_and_nothing_else() {
  for (slot_size, slots, align) in [
    (4096, 12, 4096),
    (4096, 12, 16_384),
    (4096, if cfg!(miri) { 20 } else { 40 }, 65_536),
    (12_288, 9, 16_384),
    (20_480, 13, 65_536),
    (65_536, 3, 16_384),
    (98_304, 3, 65_536),
  ] {
    // One slot stays out: the first, one inside, or the last.
    for stays in [0, slots / 2, slots - 1] {
      let back: Vec<u16> = (0..slots).filter(|&id| id != stays).collect();
      trim_case(slot_size, slots, align, &back, 0);
    }
    // All of them back, in an order that is not theirs, and some are kept. No
    // count above is a multiple of 7, so this order has each slot once.
    let mixed: Vec<u16> = (0..slots).map(|k| (k * 7 + 3) % slots).collect();
    for keep in [0, 1, slots / 3, slots, u16::MAX] {
      trim_case(slot_size, slots, align, &mixed, keep);
    }
    // None of them back.
    trim_case(slot_size, slots, align, &[], 0);
  }
}

/// A second trim finds the same slots, and an arena that was never used gives
/// back all of itself: a report counts pages, not what they held.
#[test]
fn a_trim_can_be_repeated() {
  let a = arena(65_536, 3);
  let first = a.trim(0);
  assert_eq!(a.trim(0), first);
  if memory::TRIMS {
    assert_eq!((first.slots(), first.bytes()), (3, 3 * 65_536));
  }
  assert!(a.is_full());
}

/// Every byte that `prefault` writes, seen through the slots. Under miri, a
/// page that it missed is a read of uninitialized memory.
#[cfg(not(any(memslab_msan, memslab_memcheck)))]
#[test]
fn prefault_writes_a_byte_into_every_page() {
  let residency = Residency {
    prefault: true,
    ..Residency::default()
  };
  let a = Arena::new(12_288, 3, 65_536, 0, residency).unwrap();
  let slots: Vec<Slot> = (0..3).map(|_| a.pop().unwrap()).collect();
  for slot in &slots {
    for block in 0..3 {
      // SAFETY: `block * 4096` is inside the slot, which is out.
      let byte = unsafe { slot.ptr().add(block * 4096) };
      // SAFETY: `prefault` wrote the first byte of each 4 KiB of the arena.
      let found = unsafe { byte.read_volatile() };
      assert_eq!(found, 0);
    }
  }
  for slot in slots {
    a.push(slot);
  }
}

/// A mapped arena is locked, and every other refuses.
#[test]
fn a_lock_is_had_or_is_an_error() {
  let residency = Residency {
    lock: Some(4096),
    ..Residency::default()
  };
  let locked = Arena::new(4096, 1, 4096, 0, residency);
  let mapped = cfg!(all(
    feature = "std",
    target_os = "linux",
    not(miri),
    not(memslab_heap_arenas)
  ));
  let refused = (!mapped).then_some(BuildError::LockUnsupported);
  assert_eq!(locked.err(), refused);
}

fn resolved(classes: &[ClassSpec], page: usize) -> ResolvedConfig {
  let config = PoolConfig::new().with_classes(classes);
  config.resolve_with_page(page).unwrap()
}

/// What `footprint` adds up is what the arenas have.
#[test]
fn footprint_is_what_the_arenas_take() {
  let host = PoolConfig::new().resolve().unwrap().arena_align();
  for classes in [
    &[ClassSpec::new(4096, 1)][..],
    &[ClassSpec::new(4096, 3), ClassSpec::new(12_288, 5)],
    &[ClassSpec::new(20_480, 7), ClassSpec::new(1 << 20, 2)],
  ] {
    let config = resolved(classes, host);
    let arenas = Arenas::new(&config).unwrap();
    let taken: usize = arenas
      .classes
      .iter()
      .flatten()
      .map(|arena| arena.memory.len() + arena.free.capacity() * size_of::<u16>())
      .sum();
    let counts = arenas.counts.iter().map(Vec::capacity).sum::<usize>();
    let taken = taken + counts * size_of::<u32>();
    assert_eq!(Arenas::footprint(&config), taken, "{classes:?}");
  }
}

/// On 64 KiB pages the arenas are whole pages of that size.
#[test]
fn footprint_counts_whole_pages() {
  let config = resolved(
    &[ClassSpec::new(4096, 3), ClassSpec::new(65_536, 2)],
    65_536,
  );
  assert_eq!(
    Arenas::footprint(&config),
    65_536 + 2 * 65_536 + (3 + 2) * (size_of::<u16>() + size_of::<u32>())
  );
}

fn c0() -> SizeClass {
  SizeClass::new(0).unwrap()
}

/// The arena of two slots of a pool that has one class, and the pool's arenas.
fn two_slots() -> Arenas {
  Arenas::new(&resolved(&[ClassSpec::new(4096, 2)], 4096)).unwrap()
}

/// Takes a slot of class 0.
fn take(arenas: &Arenas) -> Slot {
  arenas.get(c0()).unwrap().pop().unwrap()
}

/// Gives a slot of class 0 back.
fn give(arenas: &Arenas, slot: Slot) {
  arenas.get(c0()).unwrap().push(slot);
}

/// How many `Share`s each slot of class 0 has.
fn counts(arenas: &Arenas) -> Vec<u32> {
  arenas.counts[0].iter().map(Cell::get).collect()
}

/// I5: the last share is the slot again, and the slot is out until then.
#[test]
fn the_last_share_is_the_slot_again() {
  let arenas = two_slots();
  let slot = take(&arenas);
  let place = (slot.ptr(), slot.len(), slot.id());
  let Ok(first) = arenas.share(slot, c0()) else {
    panic!("a slot of this pool");
  };
  assert_eq!((first.ptr(), first.id()), (place.0, (c0(), place.2)));
  assert_eq!(counts(&arenas), [1, 0]);
  let second = arenas.share_again(&first).unwrap();
  let third = arenas.share_again(&second).unwrap();
  assert_eq!(counts(&arenas), [3, 0]);
  assert!(arenas.unshare(first).is_none());
  assert!(arenas.unshare(third).is_none());
  assert_eq!(counts(&arenas), [1, 0]);
  let (slot, class) = arenas.unshare(second).unwrap();
  assert_eq!((slot.ptr(), slot.len(), slot.id()), place);
  assert_eq!((class, counts(&arenas)), (c0(), Vec::from([0, 0])));
  give(&arenas, slot);
  assert!(arenas.get(c0()).unwrap().is_full());
}

/// I5: a count that has come to its end moves no more, so the slot never comes
/// back.
#[test]
fn a_full_count_stays_full() {
  let arenas = two_slots();
  let Ok(first) = arenas.share(take(&arenas), c0()) else {
    panic!("a slot of this pool");
  };
  arenas.counts[0][0].set(u32::MAX - 1);
  let second = arenas.share_again(&first).unwrap();
  assert_eq!(counts(&arenas), [u32::MAX, 0]);
  let third = arenas.share_again(&first).unwrap();
  assert_eq!(counts(&arenas), [u32::MAX, 0]);
  for share in [second, third] {
    assert!(arenas.unshare(share).is_none());
    assert_eq!(counts(&arenas), [u32::MAX, 0]);
  }
  // By hand, so that the arena is freed when it drops.
  arenas.counts[0][0].set(1);
  let (slot, _) = arenas.unshare(first).unwrap();
  give(&arenas, slot);
}

/// A share that nobody has counted is none. It gives neither another one nor the
/// slot.
#[test]
fn a_share_beyond_the_count_is_none() {
  let arenas = two_slots();
  let Ok(first) = arenas.share(take(&arenas), c0()) else {
    panic!("a slot of this pool");
  };
  let second = arenas.share_again(&first).unwrap();
  arenas.counts[0][0].set(0);
  assert!(arenas.share_again(&first).is_none());
  assert!(arenas.unshare(second).is_none());
  assert_eq!(counts(&arenas), [0, 0]);
  // By hand, so that the arena is freed when it drops.
  arenas.counts[0][0].set(1);
  let (slot, _) = arenas.unshare(first).unwrap();
  give(&arenas, slot);
}

/// A slot is found by its address, so a count of another pool is never touched.
#[test]
fn a_share_of_another_pool_is_none_of_this_one() {
  let (x, y) = (two_slots(), two_slots());
  let (Ok(ours), Err(theirs)) = (x.share(take(&x), c0()), x.share(take(&y), c0())) else {
    panic!("only its own slot");
  };
  let Ok(theirs) = y.share(theirs, c0()) else {
    panic!("its own slot");
  };
  // Both have the id 0, and `x` counts one share of it.
  let another = y.share_again(&theirs).unwrap();
  assert!(x.share_again(&theirs).is_none());
  assert!(x.unshare(another).is_none());
  assert_eq!(
    (counts(&x), counts(&y)),
    (Vec::from([1, 0]), Vec::from([2, 0]))
  );
  // A class that a pool does not have, or another one.
  let none = SizeClass::new(1).unwrap();
  let Err(slot) = x.share(take(&x), none) else {
    panic!("there is one class");
  };
  give(&x, slot);
  // By hand: `another` is gone.
  y.counts[0][0].set(1);
  for (arenas, share) in [(&x, ours), (&y, theirs)] {
    let (slot, _) = arenas.unshare(share).unwrap();
    give(arenas, slot);
  }
}

/// U2's leak branch (§3.3): an arena dropped while one of its `Slot`s is out is
/// not freed, so the slot stays allocated. It leaks by design.
#[cfg(memslab_leak_tests)]
#[test]
fn leak_arena_with_a_slot_out_is_not_freed() {
  let a = arena(4096, 1);
  let slot = a.pop().unwrap();
  let start = slot.ptr();
  drop(a);
  // SAFETY: `Drop` left the arena allocated, because a `Slot` was out (§3.3),
  // and `[start, start + 4096)` is that slot, which nothing else refers to.
  unsafe { start.as_ptr().write_bytes(0x5A, 4096) };
  // SAFETY: as above, and the line above initialized the slot.
  let read = unsafe { core::slice::from_raw_parts(start.as_ptr(), 4096) };
  assert!(read.iter().all(|&byte| byte == 0x5A));
  // `slot` goes out of scope here, and its id leaks with it.
}
