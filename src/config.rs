//! The pool configuration (design §2.2): size classes, slot ids, class
//! specs, the heap fallback policy, and the resolution that checks them. Core
//! tier, safe code: pure validation, apart from the page-size query.

use core::{alloc::Layout, fmt};

use crate::{
  BadAlign, BuildError, ClassFault, DEFAULT_MAX_HEAP_LEN, DEFAULT_SLOT_ALIGN, MAX_CLASSES,
  MAX_SLOTS, TooManyClasses,
};

/// A size class of one pool: an index, handed out by the pool.
///
/// It is a name, not a capability. A class from another pool names the class
/// at the same index in this one, if there is one.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SizeClass(ClassIndex);

/// A class index, one of `MAX_CLASSES` values by its type.
///
/// A `SizeClass` holds one, so the compiler knows that every class index is
/// below `MAX_CLASSES`, and a lookup by class needs no bound check of its own.
/// The core tier has no pool, so nothing makes a class there.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
#[cfg_attr(
  not(any(feature = "std", feature = "alloc", test)),
  expect(
    dead_code,
    reason = "the core tier has no pool, so nothing makes a class"
  )
)]
enum ClassIndex {
  C0,
  C1,
  C2,
  C3,
  C4,
  C5,
  C6,
  C7,
}

impl ClassIndex {
  /// Every index, smallest first. Its length is `MAX_CLASSES` by its type, so
  /// the enum and the constant cannot drift apart.
  #[cfg(any(feature = "std", feature = "alloc", test))]
  const ALL: [ClassIndex; MAX_CLASSES] = [
    ClassIndex::C0,
    ClassIndex::C1,
    ClassIndex::C2,
    ClassIndex::C3,
    ClassIndex::C4,
    ClassIndex::C5,
    ClassIndex::C6,
    ClassIndex::C7,
  ];
}

impl SizeClass {
  /// The class with index `index`, or `None` from `MAX_CLASSES` up.
  #[cfg(any(feature = "std", feature = "alloc", test))]
  #[inline]
  pub(crate) fn new(index: usize) -> Option<Self> {
    ClassIndex::ALL.get(index).copied().map(Self)
  }

  /// Every class a pool can have, smallest first: `MAX_CLASSES` of them.
  #[cfg(any(feature = "std", feature = "alloc"))]
  #[inline]
  pub(crate) fn all() -> impl ExactSizeIterator<Item = SizeClass> {
    ClassIndex::ALL.into_iter().map(Self)
  }

  /// The class's index among its pool's classes, smallest first.
  #[inline]
  pub const fn index(self) -> usize {
    self.0 as usize
  }
}

impl fmt::Debug for SizeClass {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_tuple("SizeClass").field(&self.index()).finish()
  }
}

/// A slot within a size class: an index below that class's slot count.
///
/// It is a name, not a capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SlotId(u16);

impl SlotId {
  /// The slot with index `id`.
  #[cfg(any(feature = "std", feature = "alloc", test))]
  #[inline]
  pub(crate) const fn new(id: u16) -> Self {
    Self(id)
  }

  /// The slot's index within its class.
  #[inline]
  pub const fn get(self) -> u16 {
    self.0
  }
}

/// One size class of a pool configuration: a slot size and a slot count.
///
/// [`new`](Self::new) asks for an exact slot size, which must be a nonzero
/// multiple of the slot alignment. [`at_least`](Self::at_least) asks for a
/// minimum, which resolves to that minimum rounded up to the slot alignment,
/// and to at least one alignment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClassSpec {
  size: u32,
  slots: u16,
  at_least: bool,
}

impl ClassSpec {
  /// A class of `slots` slots of exactly `slot_size` bytes.
  #[inline]
  pub const fn new(slot_size: u32, slots: u16) -> Self {
    Self {
      size: slot_size,
      slots,
      at_least: false,
    }
  }

  /// A class of `slots` slots of at least `min` bytes each: `min` rounded up
  /// to the slot alignment, and never below one alignment.
  #[inline]
  pub const fn at_least(min: u32, slots: u16) -> Self {
    Self {
      size: min,
      slots,
      at_least: true,
    }
  }

  /// The slot size, in bytes, for an exact spec: every spec that a resolved
  /// configuration or a pool returns is one. For an unresolved
  /// [`at_least`](Self::at_least) spec, it is the minimum.
  #[inline]
  pub const fn slot_size(&self) -> u32 {
    self.size
  }

  /// The number of slots.
  #[inline]
  pub const fn slots(&self) -> u16 {
    self.slots
  }
}

/// What a pool does with a request its size classes cannot serve.
///
/// A heap lease that a fallback hands out is aligned for a `Vec<u8>`, not to
/// the pool's slot alignment, so it does not suit direct I/O.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum HeapFallback {
  /// A request above every class is refused as `Oversize`, and one whose
  /// class has no free slot as `Exhausted`.
  Never,
  /// A request above every class is served from the heap. One whose class
  /// has no free slot is refused as `Exhausted`, which is backpressure.
  Oversize,
  /// Both are served from the heap, and the heap buffer is freed when its
  /// lease drops.
  #[default]
  OversizeAndExhausted,
}

/// The default size classes: 4, 16, 64 and 256 KiB, with 256, 256, 64 and 16
/// slots. Under the default slot alignment they resolve exact, on every host.
const DEFAULT_CLASSES: [ClassSpec; 4] = [
  ClassSpec::at_least(4 << 10, 256),
  ClassSpec::at_least(16 << 10, 256),
  ClassSpec::at_least(64 << 10, 64),
  ClassSpec::at_least(256 << 10, 16),
];

/// What every unused place of a class array holds, so that derived equality
/// and `Debug` see the same thing there whatever came before.
const NO_CLASS: ClassSpec = ClassSpec::new(0, 0);

/// A pool's configuration: its size classes, slot alignment, wipe, heap
/// fallback and heap limit, and how its arenas are held in memory.
///
/// It is plain data, built by `const` builders, and checked by
/// [`resolve`](Self::resolve).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolConfig {
  /// The explicit classes, in their first `min(given, MAX_CLASSES)` places.
  classes: [ClassSpec; MAX_CLASSES],
  /// How many classes `with_classes` was given, which may exceed
  /// `MAX_CLASSES`.
  given: usize,
  /// Whether `with_classes` replaced the default set.
  explicit: bool,
  slot_align: usize,
  zeroize: bool,
  fallback: HeapFallback,
  max_heap_len: u32,
  prefault: bool,
  lock: bool,
}

impl PoolConfig {
  /// The default configuration: the default classes, a slot alignment of
  /// [`DEFAULT_SLOT_ALIGN`], no wipe, [`HeapFallback::OversizeAndExhausted`],
  /// a heap limit of [`DEFAULT_MAX_HEAP_LEN`], and arenas that are neither
  /// faulted in nor locked when they are built.
  #[inline]
  pub const fn new() -> Self {
    Self {
      classes: [NO_CLASS; MAX_CLASSES],
      given: 0,
      explicit: false,
      slot_align: DEFAULT_SLOT_ALIGN,
      zeroize: false,
      fallback: HeapFallback::OversizeAndExhausted,
      max_heap_len: DEFAULT_MAX_HEAP_LEN,
      prefault: false,
      lock: false,
    }
  }

  /// These size classes, in place of the default set.
  ///
  /// It keeps at most [`MAX_CLASSES`] of them, and records how many it was
  /// given, so a longer list fails to resolve as
  /// [`BuildError::TooManyClasses`]. An explicit list must rise strictly in
  /// slot size: two classes that round to one size fail as
  /// [`BuildError::ClassOrder`], since an explicit list never merges.
  #[inline]
  #[must_use]
  pub const fn with_classes(self, classes: &[ClassSpec]) -> Self {
    // A fresh array, so an earlier call leaves no class behind.
    let mut kept = [NO_CLASS; MAX_CLASSES];
    let mut from = classes;
    let mut into: &mut [ClassSpec] = &mut kept;
    while let (Some((first, rest)), Some((place, places))) =
      (from.split_first(), into.split_first_mut())
    {
      *place = *first;
      from = rest;
      into = places;
    }
    Self {
      classes: kept,
      given: classes.len(),
      explicit: true,
      ..self
    }
  }

  /// The slot alignment, in bytes: a power of two of at least
  /// [`DEFAULT_SLOT_ALIGN`], or the configuration fails to resolve as
  /// [`BuildError::SlotAlign`].
  #[inline]
  #[must_use]
  pub const fn with_slot_align(self, align: usize) -> Self {
    Self {
      slot_align: align,
      ..self
    }
  }

  /// Whether the pool's leases wipe what they committed when they are
  /// returned.
  #[inline]
  #[must_use]
  pub const fn with_zeroize_on_return(self, on: bool) -> Self {
    Self {
      zeroize: on,
      ..self
    }
  }

  /// What the pool does with a request its classes cannot serve.
  #[inline]
  #[must_use]
  pub const fn with_heap_fallback(self, fallback: HeapFallback) -> Self {
    Self { fallback, ..self }
  }

  /// The limit on one heap allocation, in bytes.
  #[inline]
  #[must_use]
  pub const fn with_max_heap_len(self, len: u32) -> Self {
    Self {
      max_heap_len: len,
      ..self
    }
  }

  /// Whether the pool touches every page of its arenas while it is built.
  ///
  /// Then the first use of a slot finds its memory in place, and waits for no
  /// page fault. On a machine with several memory nodes the pages come from the
  /// node of the core that builds the pool, so pin the thread first. The system
  /// can still swap the pages out, unless they are locked
  /// ([`with_lock`](Self::with_lock)), and a trim gives them back.
  #[inline]
  #[must_use]
  pub const fn with_prefault(self, on: bool) -> Self {
    Self {
      prefault: on,
      ..self
    }
  }

  /// Whether the pool locks its arenas into memory, so that their pages are
  /// never swapped out. Locking also faults in every page, as
  /// [`with_prefault`](Self::with_prefault) does.
  ///
  /// It needs arenas that the pool maps itself, as it does with `std` on Linux.
  /// Elsewhere the pool is refused when it is built, as
  /// [`BuildError::LockUnsupported`].
  ///
  /// The kernel holds all the memory that a process has locked against one
  /// limit, `RLIMIT_MEMLOCK`, by default 8 MiB. A pool that would go past it is
  /// refused as [`BuildError::Lock`], which says how much the pool needs and how
  /// much is allowed. An arena counts for as long as it is mapped, which is for
  /// good if one of its leases was forgotten.
  ///
  /// A locked pool is never trimmed. A heap lease, which the pool's
  /// [`HeapFallback`] hands out, is not locked.
  #[inline]
  #[must_use]
  pub const fn with_lock(self, on: bool) -> Self {
    Self { lock: on, ..self }
  }

  /// The explicit size classes, or `None` for the default set.
  #[inline]
  pub fn classes(&self) -> Option<&[ClassSpec]> {
    if self.explicit {
      self.classes.get(..self.given.min(MAX_CLASSES))
    } else {
      None
    }
  }

  /// The slot alignment, in bytes.
  #[inline]
  pub const fn slot_align(&self) -> usize {
    self.slot_align
  }

  /// Whether the pool's leases wipe what they committed when they are
  /// returned.
  #[inline]
  pub const fn zeroize_on_return(&self) -> bool {
    self.zeroize
  }

  /// What the pool does with a request its classes cannot serve.
  #[inline]
  pub const fn heap_fallback(&self) -> HeapFallback {
    self.fallback
  }

  /// The limit on one heap allocation, in bytes.
  #[inline]
  pub const fn max_heap_len(&self) -> u32 {
    self.max_heap_len
  }

  /// Whether the pool touches every page of its arenas while it is built.
  #[inline]
  pub const fn prefault(&self) -> bool {
    self.prefault
  }

  /// Whether the pool locks its arenas into memory.
  #[inline]
  pub const fn lock(&self) -> bool {
    self.lock
  }

  /// Checks the configuration, and resolves every class to an exact slot
  /// size.
  ///
  /// It makes every check but the allocation of the arenas and their lock, and
  /// runs on any thread. The arena alignment is the larger of the host's page
  /// size and the slot alignment. The page size sets nothing else, so a
  /// configuration resolves to the same classes on every host.
  ///
  /// # Errors
  ///
  /// A [`BuildError`] for the first fault, checked in this order: the slot
  /// alignment; the number of classes; then each class in list order, its
  /// slot size, its slot count and its order; and last, each resolved
  /// class's arena.
  #[inline]
  pub fn resolve(&self) -> Result<ResolvedConfig, BuildError> {
    self.resolve_with_page(host_page_size())
  }

  /// [`resolve`](Self::resolve), with `page` as the host's page size.
  #[inline]
  pub(crate) fn resolve_with_page(&self, page: usize) -> Result<ResolvedConfig, BuildError> {
    let slot_align = self.slot_align;
    if slot_align < DEFAULT_SLOT_ALIGN || !slot_align.is_power_of_two() {
      return Err(BuildError::SlotAlign(BadAlign::new(slot_align)));
    }
    // The arena alignment must be a power of two. A page size that is not one
    // is ignored, and a failed query reads as `usize::MAX`, which is not one.
    let arena_align = if page.is_power_of_two() {
      page.max(slot_align)
    } else {
      slot_align
    };
    let list: &[ClassSpec] = if self.explicit {
      if self.given > MAX_CLASSES {
        return Err(BuildError::TooManyClasses(TooManyClasses::new(self.given)));
      }
      if self.given == 0 {
        return Err(BuildError::NoClasses);
      }
      self.classes.get(..self.given).unwrap_or_default()
    } else {
      &DEFAULT_CLASSES
    };

    let mut classes = [NO_CLASS; MAX_CLASSES];
    let mut len = 0_usize;
    for (position, spec) in list.iter().enumerate() {
      let size = slot_size_of(*spec, slot_align, position)?;
      if !(1..=MAX_SLOTS).contains(&spec.slots) {
        return Err(BuildError::SlotCount(ClassFault::new(
          position, size, spec.slots,
        )));
      }
      if let Some(prev) = len.checked_sub(1).and_then(|last| classes.get_mut(last)) {
        if size < prev.size || (size == prev.size && self.explicit) {
          return Err(BuildError::ClassOrder(ClassFault::new(
            position, size, spec.slots,
          )));
        }
        if size == prev.size {
          // The default set only: a raised slot alignment rounded two of its
          // classes to one size, and they merge, slots and all.
          let slots = prev.slots.saturating_add(spec.slots);
          if slots > MAX_SLOTS {
            return Err(BuildError::SlotCount(ClassFault::new(
              position, size, slots,
            )));
          }
          prev.slots = slots;
          continue;
        }
      }
      let Some(place) = classes.get_mut(len) else {
        // Unreachable: the list holds at most `MAX_CLASSES` classes.
        return Err(BuildError::TooManyClasses(TooManyClasses::new(list.len())));
      };
      *place = ClassSpec::new(size, spec.slots);
      len = len.saturating_add(1);
    }

    let resolved = classes.get(..len).unwrap_or_default();
    for (position, spec) in resolved.iter().enumerate() {
      if !arena_fits(*spec, arena_align) {
        return Err(BuildError::ArenaTooLarge(ClassFault::new(
          position, spec.size, spec.slots,
        )));
      }
    }
    Ok(ResolvedConfig {
      classes,
      len,
      slot_align,
      arena_align,
      zeroize: self.zeroize,
      fallback: self.fallback,
      max_heap_len: self.max_heap_len,
      prefault: self.prefault,
      lock: self.lock,
    })
  }
}

impl Default for PoolConfig {
  #[inline]
  fn default() -> Self {
    Self::new()
  }
}

/// A configuration that resolved: exact size classes, and the slot and arena
/// alignments.
///
/// [`PoolConfig::resolve`] makes one. It is `Copy`, `Send` and `Sync`, so a
/// configuration checked once on one thread can build pools on others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedConfig {
  /// The exact classes, rising in slot size, in their first `len` places.
  classes: [ClassSpec; MAX_CLASSES],
  len: usize,
  slot_align: usize,
  arena_align: usize,
  zeroize: bool,
  fallback: HeapFallback,
  max_heap_len: u32,
  prefault: bool,
  lock: bool,
}

impl ResolvedConfig {
  /// The size classes, smallest first. Every spec is exact.
  #[inline]
  pub fn classes(&self) -> &[ClassSpec] {
    self.classes.get(..self.len).unwrap_or_default()
  }

  /// The slot alignment, in bytes.
  #[inline]
  pub const fn slot_align(&self) -> usize {
    self.slot_align
  }

  /// The arena alignment, in bytes: the larger of the host's page size and
  /// the slot alignment.
  #[inline]
  pub const fn arena_align(&self) -> usize {
    self.arena_align
  }

  /// Whether the pool's leases wipe what they committed when they are
  /// returned.
  #[inline]
  pub const fn zeroize_on_return(&self) -> bool {
    self.zeroize
  }

  /// What the pool does with a request its classes cannot serve.
  #[inline]
  pub const fn heap_fallback(&self) -> HeapFallback {
    self.fallback
  }

  /// The limit on one heap allocation, in bytes.
  #[inline]
  pub const fn max_heap_len(&self) -> u32 {
    self.max_heap_len
  }

  /// Whether the pool touches every page of its arenas while it is built.
  #[inline]
  pub const fn prefault(&self) -> bool {
    self.prefault
  }

  /// Whether the pool locks its arenas into memory.
  #[inline]
  pub const fn lock(&self) -> bool {
    self.lock
  }
}

/// The slot size `spec` resolves to under `slot_align`, a power of two.
#[inline]
fn slot_size_of(spec: ClassSpec, slot_align: usize, position: usize) -> Result<u32, BuildError> {
  let fault = ClassFault::new(position, spec.size, spec.slots);
  let Ok(align) = u64::try_from(slot_align) else {
    return Err(BuildError::SlotSize(fault));
  };
  if spec.at_least {
    // In `u64`, where rounding a `u32` up to an alignment that a `usize`
    // holds cannot overflow; the result must still fit a `u32`.
    return u64::from(spec.size)
      .checked_next_multiple_of(align)
      .map(|rounded| rounded.max(align))
      .and_then(|size| u32::try_from(size).ok())
      .ok_or(BuildError::SlotSize(fault));
  }
  if spec.size == 0 {
    return Err(BuildError::SlotSize(fault));
  }
  if !u64::from(spec.size).is_multiple_of(align) {
    return Err(BuildError::SlotNotAligned(fault));
  }
  Ok(spec.size)
}

/// Whether the arena of `spec`, its slots rounded up to `arena_align`, has a
/// layout: at most `isize::MAX` bytes. Every step is checked, and only a
/// 32-bit `usize` can fail one.
#[inline]
fn arena_fits(spec: ClassSpec, arena_align: usize) -> bool {
  usize::try_from(spec.size)
    .ok()
    .and_then(|size| size.checked_mul(usize::from(spec.slots)))
    .and_then(|bytes| bytes.checked_next_multiple_of(arena_align))
    .is_some_and(|bytes| Layout::from_size_align(bytes, arena_align).is_ok())
}

/// The host's page size: rustix's answer with `std` on Unix, and
/// [`DEFAULT_SLOT_ALIGN`] elsewhere. ESP-IDF counts as elsewhere: rustix has
/// no `param` module there.
#[inline]
fn host_page_size() -> usize {
  #[cfg(all(feature = "std", unix, not(target_os = "espidf")))]
  {
    rustix::param::page_size()
  }
  #[cfg(not(all(feature = "std", unix, not(target_os = "espidf"))))]
  {
    DEFAULT_SLOT_ALIGN
  }
}

#[cfg(test)]
mod tests;
