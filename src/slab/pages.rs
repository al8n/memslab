//! Which pages `trim` gives back, and [`Trimmed`], its report. Arithmetic over
//! slot ids: safe code that touches no slot.
//!
//! A page may go back only when every slot that touches it is free and was
//! chosen. A slot is a multiple of 4 KiB, and a page can have 16 or 64 KiB, so
//! a page at the edge of a run of chosen slots can also hold a neighbour that
//! is in use. The pages of a run are therefore those that lie wholly inside
//! it: its start is rounded up, and its end is rounded down.
//! `madvise` rounds the other way: it takes a length up to a whole page.

use core::{cell::Cell, ops::Range};

/// What [`LocalSlabPool::trim`](crate::LocalSlabPool::trim) gave back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Trimmed {
  slots: u32,
  bytes: usize,
}

impl Trimmed {
  /// The free slots whose memory went back, all of it. A slot that shares a
  /// page with one that stayed is not counted.
  #[inline]
  pub const fn slots(&self) -> u32 {
    self.slots
  }

  /// The bytes that went back, in whole pages. Pages that held no memory in
  /// the first place are counted too.
  #[inline]
  pub const fn bytes(&self) -> usize {
    self.bytes
  }

  /// Adds `pages`, which went back, of an arena of slots of `slot_size`
  /// bytes.
  #[inline]
  pub(super) fn add_pages(&mut self, pages: &Range<usize>, slot_size: u32) {
    let slots = slots_within(pages, slot_size).unwrap_or(0);
    self.slots = self.slots.saturating_add(slots);
    self.bytes = self
      .bytes
      .saturating_add(pages.end.saturating_sub(pages.start));
  }

  /// Adds what another arena gave back.
  #[inline]
  pub(super) fn merge(&mut self, other: Trimmed) {
    self.slots = self.slots.saturating_add(other.slots);
    self.bytes = self.bytes.saturating_add(other.bytes);
  }
}

/// A run of neighbouring slots: `first` to `last`, both included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Run {
  first: u16,
  last: u16,
}

impl Run {
  /// The whole pages inside the run, as offsets from the arena's start, which
  /// lies on a page. `None` when the run holds no whole page, or when `page`
  /// is not a power of two.
  ///
  /// Every byte of the result belongs to a slot of the run, and both ends are
  /// multiples of `page`.
  #[inline]
  pub(super) fn whole_pages(self, slot_size: u32, page: usize) -> Option<Range<usize>> {
    if !page.is_power_of_two() {
      return None;
    }
    let slot_size = usize::try_from(slot_size).ok()?;
    let start = usize::from(self.first).checked_mul(slot_size)?;
    let end = usize::from(self.last)
      .checked_add(1)?
      .checked_mul(slot_size)?;
    // Inward at both ends.
    let start = start.checked_next_multiple_of(page)?;
    let end = end & !page.wrapping_sub(1);
    (start < end).then_some(start..end)
  }
}

/// The length of `pages`, if it is a range that the system can take as it is:
/// it lies inside an arena of `len` bytes, and both its ends are multiples of
/// `page`. The last test before the system call, which rounds a length up.
#[allow(dead_code, reason = "an arena from the allocator gives nothing back")]
#[inline]
pub(super) fn checked_len(pages: &Range<usize>, len: usize, page: usize) -> Option<usize> {
  let within = pages.end <= len;
  let whole = pages.start.is_multiple_of(page) && pages.end.is_multiple_of(page);
  if within && whole {
    pages.end.checked_sub(pages.start)
  } else {
    None
  }
}

/// How many slots of `slot_size` bytes lie wholly inside `pages`.
#[inline]
fn slots_within(pages: &Range<usize>, slot_size: u32) -> Option<u32> {
  let slot_size = usize::try_from(slot_size).ok()?;
  let first = pages
    .start
    .checked_next_multiple_of(slot_size)?
    .checked_div(slot_size)?;
  let after = pages.end.checked_div(slot_size)?;
  u32::try_from(after.saturating_sub(first)).ok()
}

/// The run at the front of `ids`, and the ids after it: the longest one in
/// which each id is one below the id before it. `None` when `ids` is empty.
///
/// Each slot of the run is an id that it read from `ids`, in whatever order
/// `ids` is. The order decides only how long the runs are.
#[inline]
pub(super) fn split_run(ids: &[Cell<u16>]) -> Option<(Run, &[Cell<u16>])> {
  let (front, mut rest) = ids.split_first()?;
  let last = front.get();
  let mut first = last;
  while let Some((next, after)) = rest.split_first() {
    if next.get().checked_add(1) != Some(first) {
      break;
    }
    first = next.get();
    rest = after;
  }
  Some((Run { first, last }, rest))
}

/// Sorts `ids` in place, largest first, by a heap sort.
///
/// Every write goes through `swap`, so no step of it can lose an id or repeat
/// one, whatever order it ends in.
#[inline]
pub(super) fn sort_descending(ids: &[Cell<u16>]) {
  // A heap with its smallest id at the root.
  for root in (0..ids.len() / 2).rev() {
    sift_down(ids, root);
  }
  // The smallest id left goes to the end of what is left, until nothing is.
  let mut heap = ids;
  while let Some((end, rest)) = heap.split_last() {
    if let Some(root) = heap.first() {
      swap(root, end);
    }
    sift_down(rest, 0);
    heap = rest;
  }
}

/// Moves the id at `root` down, until no child of it is smaller. Below `root`,
/// `heap` is a heap already.
#[inline]
fn sift_down(heap: &[Cell<u16>], mut root: usize) {
  loop {
    let left = root.wrapping_mul(2).wrapping_add(1);
    let right = left.wrapping_add(1);
    let child = match (heap.get(left), heap.get(right)) {
      (Some(a), Some(b)) if b.get() < a.get() => right,
      (Some(_), _) => left,
      (None, _) => return,
    };
    let (Some(parent), Some(smaller)) = (heap.get(root), heap.get(child)) else {
      return;
    };
    if parent.get() <= smaller.get() {
      return;
    }
    swap(parent, smaller);
    root = child;
  }
}

/// Swaps two ids. `Cell::swap` has a panic path, for cells that overlap in
/// part.
#[inline]
fn swap(a: &Cell<u16>, b: &Cell<u16>) {
  let kept = a.get();
  a.set(b.get());
  b.set(kept);
}

#[cfg(test)]
mod tests;
