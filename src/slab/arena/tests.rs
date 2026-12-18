use std::vec::Vec;

use super::{Arena, Arenas, Slot};
use crate::{BuildError, ClassFault, PoolConfig, SizeClass, SlotId};

/// An arena of `slots` slots of `slot_size` bytes, at 4096, as class 0.
fn arena(slot_size: u32, slots: u16) -> Arena {
  Arena::new(slot_size, slots, 4096, 0).unwrap()
}

#[test]
fn new_refuses_zero_size_and_zero_slots() {
  assert_eq!(
    Arena::new(0, 1, 4096, 0).err(),
    Some(BuildError::SlotSize(ClassFault::new(0, 0, 1)))
  );
  assert_eq!(
    Arena::new(4096, 0, 4096, 3).err(),
    Some(BuildError::SlotCount(ClassFault::new(3, 4096, 0)))
  );
  // Each refusal was due: the same class with the field corrected builds.
  assert!(Arena::new(4096, 1, 4096, 0).is_ok());
}

#[test]
fn new_refuses_a_layout_it_cannot_make() {
  assert_eq!(
    Arena::new(4096, 1, 3, 0).err(),
    Some(BuildError::ArenaTooLarge(ClassFault::new(0, 4096, 1)))
  );
  assert!(matches!(
    Arena::new(4096, 1, 0, 0),
    Err(BuildError::ArenaTooLarge(_))
  ));
  #[cfg(target_pointer_width = "32")]
  assert!(matches!(
    Arena::new(1 << 20, 4096, 4096, 0),
    Err(BuildError::ArenaTooLarge(_))
  ));
  // Each refusal was due: the same class at a power-of-two alignment builds.
  assert!(Arena::new(4096, 1, 4096, 0).is_ok());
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
  let base = a.base.addr().get();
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
  let base = a.base.addr().get();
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
    ptr: y.base.map_addr(|a| a.saturating_add(2 * 4096)),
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
    ptr: y.base,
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
