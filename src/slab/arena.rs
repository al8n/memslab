//! The slab arenas (design §3.3): [`Arena`], fixed-size slots in one
//! allocation with a stack of its free slot ids; [`Arenas`], one arena per
//! size class, and a count for each slot; [`Slot`], the affine token for one slot
//! that is out; and [`Share`], one of the tokens for a slot that has many.
//!
//! # The capsule
//!
//! This module is a capsule (design §4). Each of its `unsafe` operations sits
//! in a block of its own:
//! - U2: the release of an arena's memory, in `Arena`'s `Drop`;
//! - U3: `base.add(off)`, a slot's start, in `Arena::pop`;
//! - U3a: the slot-sized reborrow, `from_raw_parts_mut::<MaybeUninit<u8>>`
//!   over the slot, in `Arena::pop` (§3.2);
//! - U16: the discard of a run of free slots' pages, in `Arena::trim`;
//! - U18: the byte that is written into each page of a new arena, in
//!   `Arena::prefault`, and the pointer to it;
//! - U12, under `--cfg memslab_asan_poison` only: the calls into `sanitize.rs`
//!   that poison a slot when it is pushed, and unpoison it when it is popped.
//!
//! Every field that these proofs read is private to this module (§4, rule 1).
//! The memory itself is a `Memory`, whose promises `slab.rs` states.
//!
//! # I3, the partition
//!
//! For each arena, the free ids `free[..top]`, the `Slot`s that are out and the
//! ids that are shared partition `0..slots`: each id is in exactly one place. The
//! one exception is an id whose `Slot`, or whose last `Share`, was dropped without
//! being given back, which is in none, for good. The writers of the partition are
//! all here:
//!
//! | Writer | `free` and `top` | Why I3 holds |
//! |---|---|---|
//! | `Arenas::new`, through `Arena::new` | `[slots - 1, ..., 1, 0]`, and `top = slots` | Every id is free, and no `Slot` exists. |
//! | `pop` | `top - 1` | The id leaves the stack as its one `Slot` is made. |
//! | `push` | `free[top] = id`, then `top + 1` | The `Slot` is consumed as its id returns, and only if it matches this arena and the stack has room. |
//! | `trim`, through `sort_descending` | a permutation of `free[..top - keep]` | It only swaps two free ids, so the same ids are free, each once. |
//! | `Arenas::share` | — | The `Slot` is consumed as the id's first `Share` is made. |
//! | `Arenas::unshare` | — | The last `Share` is consumed as the `Slot` is made again (I5). |
//!
//! `trim` sorts the ids it goes through as `Arena::new` lays them out, largest
//! at the bottom. So the ids that were never popped stay below all others, in
//! order, and the slots ever touched stay a prefix (§3.1).
//!
//! **I4, the stack's length.** `free.len() == slots`: `Arena::new` pushes
//! exactly `slots` ids, and nothing else changes the length, since the stack
//! is only read through `get` and written through `Cell::set`. `push` uses it:
//! the stack has room exactly when `free.get(top)` finds a cell. No `unsafe`
//! block rests on I4. Were it broken, `push` would refuse early, which leaks,
//! or accept only a `Slot` that matches this arena, which I3 bounds.
//!
//! # I5, the count of shares
//!
//! For each id, `counts` holds how many `Share`s of it exist, the forgotten ones
//! among them, or `u32::MAX`, which it never leaves again.
//!
//! | Writer | The count | Why I5 holds |
//! |---|---|---|
//! | `share` | 0 to 1 | The first `Share` is made. |
//! | `share_again` | `+1`, and no further than `u32::MAX` | One more is made. |
//! | `unshare` | `-1`, unless it is `u32::MAX` | One is consumed. |
//!
//! So a count comes to 0 only with the last `Share`, and the slot in it is the only
//! one again. A count at `u32::MAX` may stand for more `Share`s than it can say.
//! Such a slot never comes back, which leaks it. If the count went round instead,
//! four billion forgotten `Share`s would free a slot that others still read.
//!
//! # What `pop` promises another capsule
//!
//! `slab/lease.rs`'s proofs (U0, and U4a to U8) rest on three promises about
//! the `Slot` that `pop` returns:
//! - its pointer is valid for reads and writes of `len()` bytes, which is
//!   `slot_size()`, inside one live allocation;
//! - nothing else refers to those bytes while the `Slot` exists: the id was
//!   free (I3), and no other `Slot` names it;
//! - this module neither reads nor writes the memory of a slot that is out
//!   through `base`. Under Stacked Borrows a write through the arena-wide
//!   pointer would pop the lease's tag, and under Tree Borrows a read would
//!   freeze it. `trim` writes through it, and `prefault` does, each to slots
//!   that are home.
//!
//! The arena stays allocated while one of its `Slot`s is out: `Drop` frees it
//! only when every id is home, and leaks it otherwise (§3.3).
//!
//! A `Share` keeps the first and the last of them for reads, and the arena stays
//! allocated for it too. In place of the second, others refer to the bytes only
//! through `Share`s of the same slot. And as long as one is out, no `Slot` names
//! the id (I3, I5).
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
//! - A `Slot` dropped without a push is a leaked id, which is safe. So is a slot
//!   whose `Share`s do not all come back.
//! - `share`, `share_again` and `unshare` test the slot's address and id as `push`
//!   does. They find no count for a slot of another arena, and make nothing of it.
//! - `trim` discards only bytes of slots whose ids it finds on the free stack.
//!   It runs no code of a caller, and pops nothing, so they are free until it
//!   returns.
//! - Dropping an `Arenas` while one of its `Slot`s is held leaks that arena
//!   (§3.3), so the held `Slot` can never match a later arena.
//! - `Slot::ptr` returns a raw pointer. Using it needs `unsafe`, in a capsule,
//!   with its own proof.
//!
//! # The canaries
//!
//! Two cfgs that no shipped build sets each plant a defect here that CI's memory
//! gates must report (`tests/canary.rs`):
//! - `memslab_canary_alias`: `pop` does not store `top`, so the next pop leases the
//!   same slot again;
//! - `memslab_canary_share`: `unshare` takes the last `Share` but one for the last,
//!   so the slot goes back while somebody still reads it.

use core::{alloc::Layout, cell::Cell, mem::MaybeUninit, ptr::NonNull, slice};
use std::vec::Vec;

use super::{
  memory::{self, Memory},
  pages::{Trimmed, sort_descending, split_run},
};
use crate::{BuildError, ClassFault, ClassSpec, MAX_CLASSES, ResolvedConfig, SizeClass, SlotId};

/// The smallest page a host has, in bytes.
const SMALLEST_PAGE: usize = 4096;

/// One size class's arena: `slots` slots of `slot_size` bytes in one
/// allocation, and the stack of its free slot ids.
pub(crate) struct Arena {
  /// The slots' memory, released in `Drop` (U2). It is declared before `free`:
  /// an `Option<Arena>` then keeps its `None` in the alignment that `Memory`
  /// holds, where it is a zero, which one instruction compares.
  memory: Memory,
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

// 24 (the memory) + 24 (the stack) + 4 + 2 + 2 = 56, with no padding. A lookup
// by class multiplies by this size, on every checkout and return.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(size_of::<Arena>() == 56 && size_of::<Option<Arena>>() == 56);

/// What a pool asks of its arenas' pages, beyond the memory itself.
#[derive(Clone, Copy, Default)]
struct Residency {
  /// The bytes that the whole pool locks into memory, if it does.
  lock: Option<usize>,
  /// Whether every page is faulted in while the arena is built.
  prefault: bool,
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

/// One of the tokens of a slot that several can read. [`Arenas::share`] makes the
/// first from the slot's `Slot`, and [`Arenas::share_again`] every other one from
/// one that is there. [`Arenas::unshare`] consumes them, and makes the `Slot` again
/// from the last.
pub(crate) struct Share {
  /// The slot, of which every one of its `Share`s has a copy. It leaves as a `Slot`
  /// only with the last of them.
  slot: Slot,
  /// The slot's class.
  class: SizeClass,
}

/// One arena per size class, and the specs they were built from.
pub(crate) struct Arenas {
  /// The arena of each class; `None` past the last class.
  classes: [Option<Arena>; MAX_CLASSES],
  /// For each class, how many `Share`s each of its slots has (I5). They lie apart
  /// from the arenas, whose size is a part of every checkout.
  counts: [Vec<Cell<u32>>; MAX_CLASSES],
  /// The exact spec of each built arena, in its first `count` places.
  specs: [ClassSpec; MAX_CLASSES],
  /// How many classes were built.
  count: u8,
  /// The alignment every arena was allocated at.
  arena_align: usize,
}

impl Arena {
  /// An arena of `slots` slots of `slot_size` bytes, at `arena_align`. It
  /// proves U3 itself (§3.3): it refuses a zero slot size and a zero slot
  /// count, and builds its `Layout` from its own arguments with checked
  /// arithmetic, relying on nothing that `resolve` checked. `position` is the
  /// class's place in its configuration, which its errors carry.
  ///
  /// The free stack is allocated before the memory, so memory that cannot be
  /// had frees the stack by the stack's own drop. What `residency` asks for
  /// comes after both, on an arena that is whole, so a refusal there drops the
  /// arena, which releases it.
  #[inline]
  fn new(
    slot_size: u32,
    slots: u16,
    arena_align: usize,
    position: usize,
    residency: Residency,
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
    let Some(memory) = Memory::new(layout) else {
      return Err(BuildError::Alloc(fault));
    };
    let arena = Arena {
      memory,
      slot_size,
      slots,
      free,
      top: Cell::new(slots),
    };
    if let Some(needed) = residency.lock {
      arena.memory.lock(needed, fault)?;
    }
    if residency.prefault {
      // SAFETY: U18. The arena was made above, and has handed out no `Slot`.
      unsafe { arena.prefault() };
    }
    // Last, since a tool would report `prefault`'s writes to a marked arena,
    // and take the bytes it wrote for initialized.
    arena.memory.mark_new();
    Ok(arena)
  }

  /// Writes a byte into every page of the arena, whatever the host's page, so
  /// that no page fault is left for later, and each page is taken from the
  /// memory node of the core that runs this.
  ///
  /// # Safety
  ///
  /// No `Slot` of the arena is out.
  #[inline]
  unsafe fn prefault(&self) {
    let mut offset = 0_usize;
    while offset < self.memory.len() {
      // SAFETY: U18. `offset < len()`, so the byte lies inside the arena's
      // memory.
      let byte = unsafe { self.memory.base().add(offset) };
      // SAFETY: U18. The byte is the arena's own, live and writable, and no
      // `Slot` is out, so nothing refers to it. The write is volatile because
      // it is wanted for the page fault, not for the zero.
      unsafe { byte.write_volatile(0) };
      offset = offset.saturating_add(SMALLEST_PAGE);
    }
  }

  /// Takes the top free id off the stack, and returns the one `Slot` for it,
  /// or `None` when no id is free. A `None` changes nothing.
  #[inline]
  pub(crate) fn pop(&self) -> Option<Slot> {
    let top = self.top.get();
    // The top free id sits at index `top - 1`. On an empty stack that index
    // wraps to `usize::MAX`, which no slice holds, so `get` refuses it: one
    // test, the slice's own bound, for an empty stack and for the index.
    let id = self.free.get(usize::from(top).wrapping_sub(1))?.get();
    if id >= self.slots {
      return None;
    }
    // Below 2^47, so the product never overflows a `u64`.
    let off = u64::from(id).checked_mul(u64::from(self.slot_size))?;
    let off = usize::try_from(off).ok()?;
    let len = usize::try_from(self.slot_size).ok()?;
    // SAFETY: U3. `id < slots`, checked above, so
    // `off + slot_size <= slots * slot_size`, which is at most the size of the
    // `Layout` that `new` asked `Memory` for, and `Layout` checked that size
    // against `isize::MAX`. `Memory` has at least that many bytes (M2). So
    // `base + off` lies inside the arena's memory.
    let start = unsafe { self.memory.base().add(off) };
    // SAFETY: U3a. `[start, start + len)` is slot `id`, which lies inside the
    // arena by U3's bound, and the arena is live (M1): it is released only in
    // `Drop`. The id was on the free stack, so by I3 no `Slot` and no `Share`
    // names it, and no reference to its bytes is live: this module never refers to
    // slot memory through `base`. `MaybeUninit<u8>` needs no initialized byte.
    let bytes = unsafe { slice::from_raw_parts_mut(start.as_ptr().cast::<MaybeUninit<u8>>(), len) };
    // The `Slot`'s pointer comes from the slot-sized reborrow, so its tag
    // covers this slot and nothing else (§3.2).
    let ptr = NonNull::from(bytes).cast::<u8>();
    #[cfg(memslab_asan_poison)]
    {
      // SAFETY: U12. `[ptr, ptr + len)` is slot `id`, inside the live arena.
      unsafe { crate::sanitize::unpoison(ptr, len) };
    }
    // Stored last, so every early return above changes nothing. `top` is at
    // least 1 here, since index `top - 1` was in bounds, so this does not
    // wrap. CANARY, under `memslab_canary_alias` only: it is not stored, so
    // the next pop leases the same slot again; see tests/canary.rs.
    #[cfg(not(memslab_canary_alias))]
    self.top.set(top.wrapping_sub(1));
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
    if !self.slot_matches(slot.ptr.addr().get(), id) {
      return;
    }
    // The stack has room exactly when `top < slots`, which by I4 is exactly
    // when `free.get(top)` finds a cell. A full stack refuses the slot here.
    let Some(cell) = self.free.get(usize::from(top)) else {
      return;
    };
    // `top < free.len() <= u16::MAX`, so this does not wrap. Were it to, the
    // stack would lose its ids, which leaks them and duplicates none (I3).
    let new_top = top.wrapping_add(1);
    #[cfg(memslab_asan_poison)]
    if let Ok(len) = usize::try_from(self.slot_size) {
      // SAFETY: U12. The slot matched this arena: `[slot.ptr, slot.ptr + len)`
      // is slot `id`, inside the live arena.
      unsafe { crate::sanitize::poison(slot.ptr, len) };
    }
    cell.set(id);
    self.top.set(new_top);
  }

  /// Gives the memory of free slots back to the system: of all but the `keep`
  /// that came back last, which are the next to be popped. It returns what
  /// went.
  ///
  /// Of the slots it goes through, it gives back the pages that lie wholly
  /// inside a run of neighbours. A page that the system refuses is not
  /// counted.
  #[inline]
  pub(crate) fn trim(&self, keep: u16) -> Trimmed {
    let mut trimmed = Trimmed::default();
    if !memory::TRIMS {
      return trimmed;
    }
    // The stack's bottom is what came back first, or never went out.
    let cold = self.top.get().saturating_sub(keep);
    let Some(mut chosen) = self.free.get(..usize::from(cold)) else {
      return trimmed;
    };
    sort_descending(chosen);
    while let Some((run, rest)) = split_run(chosen) {
      chosen = rest;
      let Some(pages) = run.whole_pages(self.slot_size, self.memory.page()) else {
        continue;
      };
      // SAFETY: U16. Every byte of `pages` belongs to a slot of `run`:
      // `whole_pages` rounds inward. `split_run` read each id of `run` from
      // `chosen`, which is a part of the free stack, and the ids are there
      // still: the sort swapped them among themselves, and nothing was popped
      // since. So by I3 no `Slot` and no `Share` names one of these slots, and
      // nothing refers to their bytes. Nothing relies on what they hold either: a
      // lease starts with an empty window.
      let gone = unsafe { self.memory.discard(pages.clone()) };
      if gone {
        trimmed.add_pages(&pages, self.slot_size);
      }
    }
    trimmed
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

  /// Whether every id is on the stack, so no slot of this arena is out.
  #[inline]
  fn is_full(&self) -> bool {
    self.top.get() == self.slots
  }

  /// Whether `ptr`, an address as `addr().get()`, is slot `id` of this arena:
  /// `id < slots`, and `ptr == base + id * slot_size`.
  ///
  /// With `id < slots`, a matching address lies inside this arena's
  /// allocation, and no other live allocation overlaps it, so the test is
  /// complete, even against an adjacent arena of another slot size (§3.5).
  #[inline]
  fn slot_matches(&self, ptr: usize, id: u16) -> bool {
    if id >= self.slots {
      return false;
    }
    // A `u16` times a `u32` fits a `u64`. After the id bound above, `off` is
    // below `memory.len()`, which is a `usize`, so the conversion cannot
    // refuse on any target.
    let off = u64::from(id)
      .checked_mul(u64::from(self.slot_size))
      .and_then(|off| usize::try_from(off).ok());
    // `id < slots`, so `off < slots * slot_size <= memory.len()`. The arena is
    // one allocation (M1), and an allocation ends at or below `usize::MAX`
    // (`core::ptr`'s allocation rules), so the sum does not wrap.
    off.map(|off| self.memory.base().addr().get().wrapping_add(off)) == Some(ptr)
  }
}

impl Drop for Arena {
  #[inline]
  fn drop(&mut self) {
    // A slot is out: a forgotten lease or share, or a push that refused. The arena
    // is leaked, so that the slot's memory stays allocated (§3.3).
    if !self.is_full() {
      return;
    }
    // SAFETY: U2. Only this `Drop` releases the memory, once. Every id is on
    // the stack, so by I3 no `Slot` and no `Share` of this arena exists, and no
    // window into it remains.
    unsafe { self.memory.release() };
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

impl Share {
  /// The slot's start. Reading through it needs `unsafe`, with its own proof, and
  /// nobody may write through it.
  #[inline]
  pub(crate) fn ptr(&self) -> NonNull<u8> {
    self.slot.ptr
  }

  /// The slot's class, and its id within its arena.
  #[inline]
  pub(crate) fn id(&self) -> (SizeClass, SlotId) {
    (self.class, self.slot.id)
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
      counts: [const { Vec::new() }; MAX_CLASSES],
      specs: [ClassSpec::new(0, 0); MAX_CLASSES],
      count: 0,
      arena_align,
    };
    let residency = Residency {
      lock: config.lock().then(|| arena_bytes(config)),
      prefault: config.prefault(),
    };
    let places = arenas.classes.iter_mut().zip(arenas.specs.iter_mut());
    let places = places.zip(arenas.counts.iter_mut());
    for (position, (spec, ((class, built), counts))) in
      config.classes().iter().zip(places).enumerate()
    {
      let fault = ClassFault::new(position, spec.slot_size(), spec.slots());
      *counts = zeroes(spec.slots()).ok_or(BuildError::Alloc(fault))?;
      let arena = Arena::new(
        spec.slot_size(),
        spec.slots(),
        arena_align,
        position,
        residency,
      )?;
      *built = ClassSpec::new(arena.slot_size(), arena.slots());
      *class = Some(arena);
      arenas.count = arenas.count.saturating_add(1);
    }
    Ok(arenas)
  }

  /// The bytes that the arenas of `config` take, with their free stacks and their
  /// counts. It saturates.
  #[inline]
  pub(crate) fn footprint(config: &ResolvedConfig) -> usize {
    let each = size_of::<Cell<u16>>().saturating_add(size_of::<Cell<u32>>());
    config
      .classes()
      .iter()
      .fold(arena_bytes(config), |sum, spec| {
        sum.saturating_add(usize::from(spec.slots()).saturating_mul(each))
      })
  }

  /// Makes `slot`, which is one of `class`, a slot that several can read. A slot
  /// that is not of this pool comes back as it was.
  #[inline]
  pub(crate) fn share(&self, slot: Slot, class: SizeClass) -> Result<Share, Slot> {
    match self.count_of(&slot, class) {
      Some(count) if count.get() == 0 => {
        count.set(1);
        Ok(Share { slot, class })
      }
      _ => Err(slot),
    }
  }

  /// One more `Share` of the slot of `share`, or `None` if that is not of this
  /// pool.
  #[inline]
  pub(crate) fn share_again(&self, share: &Share) -> Option<Share> {
    let count = self.count_of(&share.slot, share.class)?;
    // Not of this pool: `share` would be counted.
    if count.get() == 0 {
      return None;
    }
    count.set(count.get().saturating_add(1));
    let Slot { ptr, len, id } = share.slot;
    Some(Share {
      slot: Slot { ptr, len, id },
      class: share.class,
    })
  }

  /// Takes `share` back. The last one of its slot is the `Slot` again, with its
  /// class.
  #[inline]
  pub(crate) fn unshare(&self, share: Share) -> Option<(Slot, SizeClass)> {
    let count = self.count_of(&share.slot, share.class)?;
    if count.get() == u32::MAX {
      return None;
    }
    let left = count.get().checked_sub(1)?;
    count.set(left);
    // CANARY, under `memslab_canary_share` only: one more reader may be left; see
    // tests/canary.rs.
    let last = if cfg!(memslab_canary_share) { 1 } else { 0 };
    (left <= last).then_some((share.slot, share.class))
  }

  /// The count of `slot`, if it is a slot of `class`'s arena.
  #[inline]
  fn count_of(&self, slot: &Slot, class: SizeClass) -> Option<&Cell<u32>> {
    let id = slot.id.get();
    if !self.get(class)?.slot_matches(slot.ptr.addr().get(), id) {
      return None;
    }
    self.counts.get(class.index())?.get(usize::from(id))
  }

  /// `trim`, on every arena.
  #[inline]
  pub(crate) fn trim(&self, keep: u16) -> Trimmed {
    let mut trimmed = Trimmed::default();
    for arena in self.classes.iter().flatten() {
      trimmed.merge(arena.trim(keep));
    }
    trimmed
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
    SizeClass::new(position)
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

/// A count of zero for each of `slots` slots, or `None` when the allocator
/// refuses.
#[inline]
fn zeroes(slots: u16) -> Option<Vec<Cell<u32>>> {
  let mut counts = Vec::new();
  counts.try_reserve_exact(usize::from(slots)).ok()?;
  for _ in 0..slots {
    // The capacity is reserved, so no push grows the counts. The guard says so to
    // the optimizer, which then drops `push`'s growth path.
    if counts.len() == counts.capacity() {
      return None;
    }
    counts.push(Cell::new(0));
  }
  Some(counts)
}

/// The bytes that the arenas of `config` take, without their guard pages: what
/// `with_lock` locks. It saturates, which only a 32-bit `usize` can reach.
#[inline]
fn arena_bytes(config: &ResolvedConfig) -> usize {
  config.classes().iter().fold(0_usize, |sum, spec| {
    let arena = arena_layout(spec.slot_size(), spec.slots(), config.arena_align());
    sum.saturating_add(arena.map_or(usize::MAX, |layout| layout.size()))
  })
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

#[cfg(test)]
mod tests;
