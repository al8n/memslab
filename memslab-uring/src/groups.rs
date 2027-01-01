//! The receive buffers that the kernel has: a group for each size class of the
//! receive pool.
//!
//! A buffer is a slot of the pool. It has a number as long as the kernel has it:
//!
//! ```text
//!          it is lent            a completion hands it over
//! no buffer ─────────▶ lent ─────────────────────────────────▶ no buffer
//!                       │                                         ▲
//!                       │ an error names it                       │
//!                       └──────────────────▶ doubtful ────────────┘
//! ```
//!
//! - **A number is free as soon as its buffer is handed over.** Whoever has the
//!   buffer then owes the ring nothing, and can give it back, keep it or drop
//!   it.
//! - **A doubtful buffer stays where it is.** After an error some releases of
//!   the kernel have used the buffer up, and others still have it. So nobody
//!   gets it, and its number is not given out again. If the kernel still had it,
//!   a later completion hands it over like any other.
//!
//! # The capsule
//!
//! It lends memory to the kernel, and believes a completion that says how much
//! of it was written. While a buffer is lent, its lease lies here and nobody
//! uses it.

use memslab::{LocalSlabPool, SizeClass, SlabLease};
use rustix::io_uring::io_uring_buf_reg;

use crate::{
  buffers::BufferRing,
  error::OutOfMemory,
  list::{Link, List},
  table::{Held, reserve},
};

/// What the ring knows about one number.
#[derive(Debug)]
struct Buffer {
  /// The memory, while the kernel has it.
  lease: Option<SlabLease>,
  /// Whether an error has named it since it was lent.
  doubtful: bool,
  /// Its neighbours among the free numbers.
  queue: Link,
}

#[inline]
fn queue(buffer: &mut Buffer) -> &mut Link {
  &mut buffer.queue
}

/// The buffers of one size class.
#[derive(Debug)]
struct Group {
  class: SizeClass,
  ring: BufferRing,
  buffers: Vec<Buffer>,
  /// The numbers without a buffer.
  free: List,
  /// How many buffers the kernel can have, but for the doubtful ones. It has
  /// fewer if it has named some in completions that were not read yet.
  lent: u32,
  doubtful: u32,
}

impl Group {
  /// A group of `len` numbers, a power of two up to 32,768, for the slots of
  /// `class`.
  #[inline]
  fn new(class: SizeClass, len: u32, page: usize) -> Result<Self, OutOfMemory> {
    let ring = BufferRing::new(len, page)?;
    let mut buffers = reserve(len)?;
    let mut free = List::EMPTY;
    for number in 0..len {
      if buffers.len() == buffers.capacity() {
        break;
      }
      buffers.push(Buffer {
        lease: None,
        doubtful: false,
        queue: Link::NONE,
      });
      free.push(&mut buffers, number, queue);
    }
    Ok(Self {
      class,
      ring,
      buffers,
      free,
      lent: 0,
      doubtful: 0,
    })
  }

  /// Lends the kernel a slot under a free number. Without one it returns the
  /// slot.
  #[inline]
  fn lend(&mut self, mut lease: SlabLease) -> Result<(), SlabLease> {
    let (Some(number), Ok(len)) = (self.free.first(), u32::try_from(lease.capacity())) else {
      return Err(lease);
    };
    self.free.remove(&mut self.buffers, number, queue);
    let Some(buffer) = self.buffers.get_mut(number as usize) else {
      return Err(lease);
    };
    // The kernel writes to the start of the slot. The window is empty and starts
    // there, so that `take` can add what was written.
    lease.clear();
    let at = lease.as_mut_ptr();
    buffer.lease = Some(lease);
    self.lent = self.lent.saturating_add(1);
    // SAFETY: the slot is a lease of ours, which lies under its number until a
    // completion that names it was read, and in no other place. A lease that
    // moves does not touch its slot. If the ring ends before that, the group is
    // leaked. There is one entry for each number that is taken, and this one was
    // free, so the kernel has fewer than there are entries.
    unsafe { self.ring.lend(at, len, number as u16) };
    #[cfg(memslab_uring_canary_twice)]
    // SAFETY: CANARY. It is unsound on purpose: the kernel has the buffer already.
    unsafe {
      self.ring.lend(at, len, number as u16);
    }
    Ok(())
  }

  /// Takes back a buffer that a completion has named, as [`Groups::take`] says.
  ///
  /// # Safety
  ///
  /// That of [`Groups::take`].
  #[inline]
  unsafe fn take(&mut self, number: u16, len: u32) -> Option<SlabLease> {
    let buffer = self.buffers.get_mut(usize::from(number))?;
    // Whoever says that there is more than the slot holds is not believed in the
    // rest either. The buffer stays where it is.
    let fits = |lease: &mut SlabLease| len as usize <= lease.capacity();
    let mut lease = buffer.lease.take_if(fits)?;
    if core::mem::take(&mut buffer.doubtful) {
      self.doubtful = self.doubtful.saturating_sub(1);
    } else {
      self.lent = self.lent.saturating_sub(1);
    }
    let number = u32::from(number);
    self.free.push_first(&mut self.buffers, number, queue);
    // CANARY: the whole slot counts as written.
    let len = if cfg!(memslab_uring_canary_length) {
      lease.capacity()
    } else {
      len as usize
    };
    // SAFETY: the window was empty and started where the slot does when the
    // buffer was lent, so its spare room starts where the kernel has written
    // `len` bytes, by the caller's word. They fit.
    unsafe { lease.commit(len) }.ok()?;
    Some(lease)
  }

  /// Notes that an error has named the buffer.
  #[inline]
  fn doubt(&mut self, number: u16) {
    // CANARY: the buffer counts as unused after an error.
    if cfg!(memslab_uring_canary_error) {
      // SAFETY: CANARY. It is unsound on purpose: the kernel may still have it.
      drop(unsafe { self.take(number, 0) });
      return;
    }
    let Some(buffer) = self.buffers.get_mut(usize::from(number)) else {
      return;
    };
    if buffer.lease.is_some() && !buffer.doubtful {
      buffer.doubtful = true;
      self.lent = self.lent.saturating_sub(1);
      self.doubtful = self.doubtful.saturating_add(1);
    }
  }
}

/// The groups of a ring. Group `n` lends the slots of the pool's class `n`.
#[derive(Debug)]
pub(crate) struct Groups {
  groups: Held<Group>,
  /// One bit per group that currently has at least one free buffer-ring number
  /// waiting to be filled from the pool.
  needs_fill: u8,
}

impl Groups {
  /// The memory that one number of a group takes, in bytes.
  pub(crate) const PLACE: usize = size_of::<Buffer>() + size_of::<rustix::io_uring::io_uring_buf>();

  /// A group of `len` numbers for each class of `pool`, on a machine with pages
  /// of `page` bytes. No buffer is lent yet.
  #[inline]
  pub(crate) fn new(pool: &LocalSlabPool, len: u32, page: usize) -> Result<Self, OutOfMemory> {
    let classes = pool.classes();
    let mut groups = reserve(classes.len() as u32)?;
    for (class, _) in classes {
      groups.push(Group::new(class, len, page)?);
    }
    let mut this = Self {
      groups: Held::new(groups),
      needs_fill: 0,
    };
    for group in 0..this.len() {
      this.sync_needs_fill(group);
    }
    Ok(this)
  }

  /// Sets or clears `group`'s bit in `needs_fill` to match whether `group.free`
  /// is non-empty.
  #[inline]
  fn sync_needs_fill(&mut self, group: u8) {
    if let Some(entry) = self.groups.get(usize::from(group)) {
      let bit = 1_u8.wrapping_shl(u32::from(group));
      if entry.free.is_empty() {
        self.needs_fill &= !bit;
      } else {
        self.needs_fill |= bit;
      }
    }
  }

  /// Says whether the kernel may use a buffer. If it may, a drop leaks them all,
  /// and the memory in which they are lent.
  #[inline]
  pub(crate) const fn hold(&mut self, held: bool) {
    self.groups.hold(held);
  }

  /// What the kernel has to be told about each group.
  #[inline]
  pub(crate) fn registrations(&self) -> impl Iterator<Item = io_uring_buf_reg> + '_ {
    (0..)
      .zip(self.groups.iter())
      .map(|(number, group)| group.ring.registration(number))
  }

  /// How many groups there are.
  #[inline]
  pub(crate) fn len(&self) -> u8 {
    // A pool has eight classes at the most.
    self.groups.len() as u8
  }

  /// Bitmask of groups that have at least one free buffer-ring number to fill.
  #[inline]
  pub(crate) const fn needs_fill(&self) -> u8 {
    self.needs_fill
  }

  /// Bitmask computed directly from each group's free list, for model checks.
  #[cfg(any(test, memslab_uring_sim))]
  pub(crate) fn expected_needs_fill(&self) -> u8 {
    let mut mask = 0_u8;
    for (index, group) in self.groups.iter().enumerate() {
      if !group.free.is_empty() {
        mask |= 1_u8.wrapping_shl(index as u32);
      }
    }
    mask
  }

  /// How many buffers of `group` the kernel can have.
  #[inline]
  pub(crate) fn lent(&self, group: u8) -> u32 {
    self
      .groups
      .get(usize::from(group))
      .map_or(0, |group| group.lent)
  }

  /// How many buffers the kernel can have in all, and how many are doubtful.
  #[inline]
  pub(crate) fn counts(&self) -> (u32, u32) {
    self.groups.iter().fold((0, 0), |(lent, doubtful), group| {
      (
        lent.saturating_add(group.lent),
        doubtful.saturating_add(group.doubtful),
      )
    })
  }

  /// Lends slots of `pool` under the free numbers of `group`, as far as there
  /// are any of both.
  #[inline]
  pub(crate) fn fill(&mut self, group: u8, pool: &LocalSlabPool) {
    if let Some(entry) = self.groups.get_mut(usize::from(group)) {
      while !entry.free.is_empty() {
        let Some(lease) = pool.checkout_slot(entry.class) else {
          break;
        };
        if entry.lend(lease).is_err() {
          break;
        }
      }
    }
    self.sync_needs_fill(group);
  }

  /// Lends a buffer that the kernel has filled before once more. If the group
  /// has no use for it, it goes back to its pool.
  #[inline]
  pub(crate) fn lend_again(&mut self, lease: SlabLease) {
    if let Some((class, _)) = lease.slot()
      && let Some(group) = self.groups.get_mut(class.index())
    {
      drop(group.lend(lease));
      self.sync_needs_fill(class.index() as u8);
    }
  }

  /// Takes back the buffer `number` of `group`, which a completion has handed
  /// over, with the `len` bytes that were written to it. Its number is free then.
  ///
  /// Returns nothing if the kernel cannot have had that buffer, or cannot have
  /// written so much to it.
  ///
  /// # Safety
  ///
  /// A completion that was read has said that the kernel is done with the
  /// buffer, and has written `len` bytes to its start.
  #[inline]
  pub(crate) unsafe fn take(&mut self, group: u8, number: u16, len: u32) -> Option<SlabLease> {
    let slot = group;
    let group = self.groups.get_mut(usize::from(slot))?;
    // SAFETY: the caller's.
    let lease = unsafe { group.take(number, len) };
    self.sync_needs_fill(slot);
    lease
  }

  /// Notes that an error has named the buffer `number` of `group`.
  #[inline]
  pub(crate) fn doubt(&mut self, group: u8, number: u16) {
    if let Some(entry) = self.groups.get_mut(usize::from(group)) {
      entry.doubt(number);
      self.sync_needs_fill(group);
    }
  }
}

#[cfg(test)]
mod tests;
