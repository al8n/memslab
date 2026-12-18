//! The slab arenas (design §3.3): [`Arena`], one allocation of fixed-size
//! slots with a stack of its free slot ids; [`Arenas`], one arena per size
//! class; and [`Slot`], the affine token for one slot that is out.
//!
//! # The capsule
//!
//! This module is a capsule (design §4). Each of its `unsafe` operations sits
//! in a block of its own:
//! - U1: `alloc(layout)` for an arena, in `Arena::new`;
//! - U2: `dealloc(base, layout)`, in `Arena`'s `Drop`;
//! - U3: `base.add(off)`, a slot's start, in `Arena::pop`;
//! - U3a: the slot-sized reborrow, `from_raw_parts_mut::<MaybeUninit<u8>>`
//!   over the slot, in `Arena::pop` (§3.2);
//! - U12, under `--cfg memslab_asan_poison` only: the calls into `sanitize.rs`
//!   that poison the whole arena when it is built and each slot when it is
//!   pushed, and unpoison a slot when it is popped.
//!
//! Every field that these proofs read is private to this module (§4, rule 1).
//!
//! # I3, the partition
//!
//! For each arena, the free ids `free[..top]` and the `Slot`s that are out
//! partition `0..slots`: each id is in exactly one place. The one exception
//! is an id whose `Slot` was dropped without a push, which is in neither, for
//! good. The writers of the partition are all here:
//!
//! | Writer | `free` and `top` | Why I3 holds |
//! |---|---|---|
//! | `Arenas::new`, through `Arena::new` | `[slots - 1, ..., 1, 0]`, and `top = slots` | Every id is free, and no `Slot` exists. |
//! | `pop` | `top - 1` | The id leaves the stack as its one `Slot` is made. |
//! | `push` | `free[top] = id`, then `top + 1` | The `Slot` is consumed as its id returns, and only if it matches this arena and the stack has room. |
//!
//! # What `pop` promises another capsule
//!
//! `slab/lease.rs`'s proofs (U0, and U4a to U8) rest on three promises about
//! the `Slot` that `pop` returns:
//! - its pointer is valid for reads and writes of `len()` bytes, which is
//!   `slot_size()`, inside one live allocation;
//! - nothing else refers to those bytes while the `Slot` exists: the id was
//!   free (I3), and no other `Slot` names it;
//! - this module neither reads nor writes slot memory through `base` while a
//!   `Slot` is out. Under Stacked Borrows a write through the arena-wide
//!   pointer would pop the lease's tag, and under Tree Borrows a read would
//!   freeze it.
//!
//! The arena stays allocated while one of its `Slot`s is out: `Drop` frees it
//! only when every id is home, and leaks it otherwise (§3.3).
//!
//! A `Slot` carries its length, so a lease takes its capacity from the `Slot`
//! that `pop`'s proof made, not from a second accessor. It costs one `u32`
//! store in `pop`, and a `Slot` stays 16 bytes on 64-bit targets.
//!
//! # Every `pub(crate)` function is sound for any caller (§3.3)
//!
//! - `pop` hands out a free id exactly once.
//! - `push` accepts only a `Slot`, which only `pop` makes. It checks the
//!   slot's address and id against this arena, and the stack's room, before
//!   it takes the slot back. A `Slot` that fails is leaked, never pushed, so a
//!   corrupt `Slot`, or one from another arena, becomes a leak. A second
//!   `Slot` of an id that is already home is refused only when the stack is
//!   full: soundness rests on `Slot` being affine (U0), so no second `Slot` of
//!   an id exists, and I3's gates, the pool model, the `lease_ops` fuzz target
//!   and the alias canary, catch the rest.
//! - A `Slot` dropped without a push is a leaked id, which is safe.
//! - Dropping an `Arenas` while one of its `Slot`s is held leaks that arena
//!   (§3.3), so the held `Slot` can never match a later arena.
//! - `Slot::ptr` returns a raw pointer. Using it needs `unsafe`, in a capsule,
//!   with its own proof.
//!
//! # The canary
//!
//! `memslab_canary_alias`, a cfg that no shipped build sets, plants a defect
//! here that miri must report (`tests/canary.rs`): `pop` does not store `top`,
//! so the next pop leases the same slot again.

use core::{alloc::Layout, cell::Cell, mem::MaybeUninit, ptr::NonNull, slice};
use std::{
  alloc::{alloc, dealloc},
  vec::Vec,
};

use crate::{BuildError, ClassFault, ClassSpec, MAX_CLASSES, ResolvedConfig, SizeClass, SlotId};

/// One size class's arena: `slots` slots of `slot_size` bytes in one
/// allocation, and the stack of its free slot ids.
pub(crate) struct Arena {
  /// The allocation's start, from `alloc` (U1), freed in `Drop` (U2). It is
  /// held raw, never as a `Box` or a `Vec`, whose moves would assert
  /// uniqueness over every slot (§3.1).
  base: NonNull<u8>,
  /// The allocation's layout, which `Drop` frees with.
  layout: Layout,
  /// Each slot's size, in bytes: above zero.
  slot_size: u32,
  /// The number of slots: above zero.
  slots: u16,
  /// The stack of free ids, `free[..top]`; `free.len() == slots`. It lives
  /// outside slot memory, so a free slot is never written.
  free: Vec<Cell<u16>>,
  /// How many ids are free.
  top: Cell<u16>,
}

/// One slot that is out of its arena: an affine token, with no `Clone` and
/// no `Copy`. Only [`Arena::pop`] makes one, and [`Arena::push`] consumes it.
pub(crate) struct Slot {
  /// The slot's start, carrying the slot-sized tag of U3a.
  ptr: NonNull<u8>,
  /// The slot's length, in bytes: its arena's `slot_size`.
  len: u32,
  /// The slot's id within its arena.
  id: SlotId,
}

/// One arena per size class, and the specs they were built from.
pub(crate) struct Arenas {
  /// The arena of each class; `None` past the last class.
  classes: [Option<Arena>; MAX_CLASSES],
  /// The exact spec of each built arena, in its first `count` places.
  specs: [ClassSpec; MAX_CLASSES],
  /// How many classes were built.
  count: u8,
  /// The alignment every arena was allocated at.
  arena_align: usize,
}

impl Arena {
  /// An arena of `slots` slots of `slot_size` bytes, at `arena_align`. It
  /// proves U1 and U3 itself (§3.3): it refuses a zero slot size and a zero
  /// slot count, and builds its `Layout` from its own arguments with checked
  /// arithmetic, relying on nothing that `resolve` checked. `position` is the
  /// class's place in its configuration, which its errors carry.
  ///
  /// The free stack is allocated before the arena, so an arena that cannot be
  /// allocated frees the stack by the stack's own drop.
  #[inline]
  fn new(
    slot_size: u32,
    slots: u16,
    arena_align: usize,
    position: usize,
  ) -> Result<Arena, BuildError> {
    let fault = ClassFault::new(position, slot_size, slots);
    if slot_size == 0 {
      return Err(BuildError::SlotSize(fault));
    }
    if slots == 0 {
      return Err(BuildError::SlotCount(fault));
    }
    let Some(layout) = arena_layout(slot_size, slots, arena_align) else {
      return Err(BuildError::ArenaTooLarge(fault));
    };
    let mut free = Vec::new();
    if free.try_reserve_exact(usize::from(slots)).is_err() {
      return Err(BuildError::Alloc(fault));
    }
    // `[slots - 1, ..., 1, 0]`, so the first pops take slots 0, 1, 2 and so
    // on, and the slots ever touched stay a prefix (§3.1). The capacity is
    // reserved, so no push grows the stack; the guard says so to the
    // optimizer, which then drops `push`'s growth path.
    for id in (0..slots).rev() {
      if free.len() == free.capacity() {
        return Err(BuildError::Alloc(fault));
      }
      free.push(Cell::new(id));
    }
    // SAFETY: U1. `layout`'s size is at least `slot_size * slots`, and both
    // are above zero, checked above, so it is above zero.
    let ptr = unsafe { alloc(layout) };
    let Some(base) = NonNull::new(ptr) else {
      return Err(BuildError::Alloc(fault));
    };
    #[cfg(memslab_asan_poison)]
    {
      // SAFETY: U12. `[base, base + layout.size())` is the allocation just
      // made, which is live.
      unsafe { crate::sanitize::poison(base, layout.size()) };
    }
    Ok(Arena {
      base,
      layout,
      slot_size,
      slots,
      free,
      top: Cell::new(slots),
    })
  }

  /// Takes the top free id off the stack, and returns the one `Slot` for it,
  /// or `None` when no id is free. A `None` changes nothing.
  #[inline]
  pub(crate) fn pop(&self) -> Option<Slot> {
    let top = self.top.get().checked_sub(1)?;
    let id = self.free.get(usize::from(top))?.get();
    if id >= self.slots {
      return None;
    }
    // Below 2^47, so the product never overflows a `u64`.
    let off = u64::from(id).checked_mul(u64::from(self.slot_size))?;
    let off = usize::try_from(off).ok()?;
    let len = usize::try_from(self.slot_size).ok()?;
    // SAFETY: U3. `id < slots`, checked above, so
    // `off + slot_size <= slots * slot_size`, which is at most `layout`'s
    // size, and `Layout` checked that size against `isize::MAX` in `new`. So
    // `base + off` lies inside the arena's allocation.
    let start = unsafe { self.base.add(off) };
    // SAFETY: U3a. `[start, start + len)` is slot `id`, which lies inside the
    // arena by U3's bound, and the arena is live: it is freed only in `Drop`.
    // The id was on the free stack, so by I3 no `Slot` names it, and no
    // reference to its bytes is live: this module never refers to slot memory
    // through `base`. `MaybeUninit<u8>` needs no initialized byte.
    let bytes = unsafe { slice::from_raw_parts_mut(start.as_ptr().cast::<MaybeUninit<u8>>(), len) };
    // The `Slot`'s pointer comes from the slot-sized reborrow, so its tag
    // covers this slot and nothing else (§3.2).
    let ptr = NonNull::from(bytes).cast::<u8>();
    #[cfg(memslab_asan_poison)]
    {
      // SAFETY: U12. `[ptr, ptr + len)` is slot `id`, inside the live arena.
      unsafe { crate::sanitize::unpoison(ptr, len) };
    }
    // Stored last, so every early return above changes nothing. CANARY, under
    // `memslab_canary_alias` only: it is not stored, so the next pop leases
    // the same slot again; see tests/canary.rs.
    #[cfg(not(memslab_canary_alias))]
    self.top.set(top);
    Some(Slot {
      ptr,
      len: self.slot_size,
      id: SlotId::new(id),
    })
  }

  /// Takes `slot` back onto the stack, if its address and id match this
  /// arena and the stack has room. A `slot` that fails either test is leaked:
  /// its id stays out of the stack for good, which is safe.
  #[inline]
  pub(crate) fn push(&self, slot: Slot) {
    let top = self.top.get();
    let id = slot.id.get();
    let matches = slot_matches(
      self.base.addr().get(),
      self.slot_size,
      self.slots,
      slot.ptr.addr().get(),
      id,
    );
    if !matches || top >= self.slots {
      return;
    }
    let Some(cell) = self.free.get(usize::from(top)) else {
      return;
    };
    let Some(new_top) = top.checked_add(1) else {
      return;
    };
    #[cfg(memslab_asan_poison)]
    if let Ok(len) = usize::try_from(self.slot_size) {
      // SAFETY: U12. The slot matched this arena: `[slot.ptr, slot.ptr + len)`
      // is slot `id`, inside the live arena.
      unsafe { crate::sanitize::poison(slot.ptr, len) };
    }
    cell.set(id);
    self.top.set(new_top);
  }

  /// Each slot's size, in bytes.
  #[inline]
  pub(crate) fn slot_size(&self) -> u32 {
    self.slot_size
  }

  /// The number of slots.
  #[inline]
  pub(crate) fn slots(&self) -> u16 {
    self.slots
  }

  /// How many slots are free.
  #[inline]
  pub(crate) fn free(&self) -> u16 {
    self.top.get()
  }

  /// Whether every id is on the stack, so no `Slot` of this arena exists.
  #[inline]
  fn is_full(&self) -> bool {
    self.top.get() == self.slots
  }
}

impl Drop for Arena {
  #[inline]
  fn drop(&mut self) {
    // A `Slot` is out: a forgotten lease, or a push that refused. The arena
    // is leaked, so that `Slot`'s memory stays allocated (§3.3).
    if !self.is_full() {
      return;
    }
    // SAFETY: U2. `base` came from `alloc(layout)` with this `layout` (U1),
    // and only this `Drop` frees it, once. Every id is on the stack, so by I3
    // no `Slot` of this arena exists, and no window into it remains.
    unsafe { dealloc(self.base.as_ptr(), self.layout) };
  }
}

impl Slot {
  /// The slot's start. Reading or writing through it needs `unsafe`, with
  /// its own proof.
  #[inline]
  pub(crate) fn ptr(&self) -> NonNull<u8> {
    self.ptr
  }

  /// The slot's length, in bytes.
  #[inline]
  pub(crate) fn len(&self) -> u32 {
    self.len
  }

  /// The slot's id within its arena.
  #[inline]
  pub(crate) fn id(&self) -> SlotId {
    self.id
  }
}

impl Arenas {
  /// One arena per class of `config`, built in order. A failure drops the
  /// arenas already built, which are full, so they are freed.
  #[inline]
  pub(crate) fn new(config: &ResolvedConfig) -> Result<Arenas, BuildError> {
    let arena_align = config.arena_align();
    let mut arenas = Arenas {
      classes: [const { None }; MAX_CLASSES],
      specs: [ClassSpec::new(0, 0); MAX_CLASSES],
      count: 0,
      arena_align,
    };
    let places = arenas.classes.iter_mut().zip(arenas.specs.iter_mut());
    for (position, (spec, (class, built))) in config.classes().iter().zip(places).enumerate() {
      let arena = Arena::new(spec.slot_size(), spec.slots(), arena_align, position)?;
      *built = ClassSpec::new(arena.slot_size(), arena.slots());
      *class = Some(arena);
      arenas.count = arenas.count.saturating_add(1);
    }
    Ok(arenas)
  }

  /// The arena of `class`, or `None` if this pool has no such class.
  #[inline]
  pub(crate) fn get(&self, class: SizeClass) -> Option<&Arena> {
    self.classes.get(class.index())?.as_ref()
  }

  /// The smallest class whose slot holds `len` bytes: the first spec, in
  /// rising slot size, whose slot size is at least `len`.
  #[inline]
  pub(crate) fn class_for(&self, len: usize) -> Option<SizeClass> {
    let position = self
      .specs()
      .iter()
      .position(|spec| len <= usize::try_from(spec.slot_size()).unwrap_or(usize::MAX))?;
    u8::try_from(position).ok().map(SizeClass::new)
  }

  /// The exact spec of each class, as built, smallest first.
  #[inline]
  pub(crate) fn specs(&self) -> &[ClassSpec] {
    self
      .specs
      .get(..usize::from(self.count))
      .unwrap_or_default()
  }

  /// The alignment every arena was allocated at.
  #[inline]
  pub(crate) fn arena_align(&self) -> usize {
    self.arena_align
  }
}

/// The arena's layout (§3.1): `slot_size * slots` bytes, rounded up to
/// `arena_align`, at that alignment. `None` when a step overflows, or when
/// `Layout` refuses the alignment or the size.
#[inline]
fn arena_layout(slot_size: u32, slots: u16, arena_align: usize) -> Option<Layout> {
  let size = usize::try_from(slot_size)
    .ok()?
    .checked_mul(usize::from(slots))?;
  let size = size.checked_next_multiple_of(arena_align)?;
  Layout::from_size_align(size, arena_align).ok()
}

/// Whether `id < slots` and `ptr == base + id * slot_size`, every step
/// checked. Callers pass addresses as `addr().get()`.
///
/// With `id < slots`, a matching address lies inside the arena that starts at
/// `base`, and no other live allocation overlaps it, so the test is complete,
/// even against an adjacent arena of another slot size (§3.5).
#[inline]
fn slot_matches(base: usize, slot_size: u32, slots: u16, ptr: usize, id: u16) -> bool {
  if id >= slots {
    return false;
  }
  let off = u64::from(id)
    .checked_mul(u64::from(slot_size))
    .and_then(|off| usize::try_from(off).ok());
  off.and_then(|off| base.checked_add(off)) == Some(ptr)
}

#[cfg(test)]
mod tests;
