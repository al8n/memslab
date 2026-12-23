//! The slab pool's reference model: one LIFO free stack per class, which starts
//! `[slots - 1, ..., 1, 0]`; the fallback table of `LocalSlabPool`, with
//! `Oversize`'s limit as the pool's ceiling; the fallback counters; the trim,
//! page by page; and that slots are touched one after another, which is checked
//! at each pop. Plain Rust, with no proptest, so `fuzz/` includes it too.
#![allow(dead_code)]

use std::collections::VecDeque;

use memslab::{HeapFallback, SlabLease};

/// What a checkout must give.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expect {
  /// A slot of `class`, with id `id`, of `cap` bytes.
  Slab { class: usize, id: u16, cap: usize },
  /// A heap lease of exactly `cap` bytes.
  Heap { cap: usize },
  /// `Oversize`, with its payload.
  Oversize { requested: usize, limit: usize },
  /// `Exhausted`, with its class.
  Exhausted { class: usize },
  /// `NoSuchClass`, with its class.
  NoSuchClass { class: usize },
}

/// One class of the model.
struct Class {
  size: usize,
  /// The free ids; the top is the end.
  free: Vec<u16>,
  /// The ids `0..peak` have been popped at least once, and no other.
  peak: u16,
}

/// The pool as the model sees it.
pub struct PoolModel {
  classes: Vec<Class>,
  fallback: HeapFallback,
  max_heap_len: usize,
  fallbacks: Vec<u32>,
  oversize: u32,
}

impl PoolModel {
  /// A pool of `classes`, as `(slot size, slots)`, smallest first.
  pub fn new(classes: &[(usize, u16)], fallback: HeapFallback, max_heap_len: usize) -> Self {
    Self {
      classes: classes
        .iter()
        .map(|&(size, slots)| Class {
          size,
          free: (0..slots).rev().collect(),
          peak: 0,
        })
        .collect(),
      fallback,
      max_heap_len,
      fallbacks: vec![0; classes.len()],
      oversize: 0,
    }
  }

  /// The largest slot size: the ceiling of a pool that never falls back.
  fn largest(&self) -> usize {
    self.classes.last().map_or(0, |class| class.size)
  }

  /// `checkout(min_len)`: the smallest class that holds it, or, above every
  /// class, the table's row for an oversize request.
  pub fn checkout(&mut self, min_len: usize) -> Expect {
    if let Some(class) = self.classes.iter().position(|class| min_len <= class.size) {
      return self.checkout_class(class);
    }
    if matches!(self.fallback, HeapFallback::Never) {
      return Expect::Oversize {
        requested: min_len,
        limit: self.largest(),
      };
    }
    if min_len > self.max_heap_len {
      return Expect::Oversize {
        requested: min_len,
        limit: self.largest().max(self.max_heap_len),
      };
    }
    self.oversize = self.oversize.saturating_add(1);
    Expect::Heap { cap: min_len }
  }

  /// `checkout_class(class)`: a pop, or the table's row for an empty class.
  pub fn checkout_class(&mut self, class: usize) -> Expect {
    let falls_back = matches!(self.fallback, HeapFallback::OversizeAndExhausted);
    let max_heap_len = self.max_heap_len;
    let Some(model) = self.classes.get_mut(class) else {
      return Expect::NoSuchClass { class };
    };
    let size = model.size;
    if let Some(id) = model.free.pop() {
      // An id that is popped for the first time is the next one up.
      if id >= model.peak {
        assert_eq!(
          id, model.peak,
          "class {class} first popped slot {id} out of order"
        );
        model.peak = model.peak.saturating_add(1);
      }
      return Expect::Slab {
        class,
        id,
        cap: size,
      };
    }
    if falls_back && size <= max_heap_len {
      if let Some(count) = self.fallbacks.get_mut(class) {
        *count = count.saturating_add(1);
      }
      return Expect::Heap { cap: size };
    }
    Expect::Exhausted { class }
  }

  /// `checkout_slot(class)`: a pop, or nothing, which is not counted.
  pub fn checkout_slot(&mut self, class: usize) -> Option<Expect> {
    let has_slot = self.free(class) > 0;
    has_slot.then(|| self.checkout_class(class))
  }

  /// `trim(keep)` where the arenas are mapped, in pages of `page` bytes: the
  /// slots and the bytes that go back. In each class it goes through all free
  /// ids but the `keep` on top, and leaves them sorted, largest at the bottom.
  ///
  /// The pages come from the definition, one by one: a page goes back when
  /// every byte of it belongs to a slot that was gone through. A slot counts
  /// when all of its pages go.
  pub fn trim(&mut self, keep: u16, page: usize) -> (u32, usize) {
    let mut trimmed = (0, 0);
    for class in &mut self.classes {
      let cold = class.free.len().saturating_sub(usize::from(keep));
      let chosen = &mut class.free[..cold];
      chosen.sort_unstable();
      chosen.reverse();
      let size = class.size;
      let goes = |byte: usize| {
        let start = byte / page * page;
        (start..start + page)
          .step_by(4096)
          .all(|byte| chosen.iter().any(|&id| usize::from(id) == byte / size))
      };
      for slot in chosen.iter().map(|&id| usize::from(id) * size) {
        let gone = (slot..slot + size)
          .step_by(4096)
          .filter(|&byte| goes(byte))
          .count();
        trimmed.0 += u32::from(gone * 4096 == size);
        trimmed.1 += gone * 4096;
      }
    }
    trimmed
  }

  /// A dropped or moved slab lease's id returns to its class, on top.
  pub fn give_back(&mut self, slot: Option<(usize, u16)>) {
    if let Some((class, id)) = slot
      && let Some(model) = self.classes.get_mut(class)
    {
      model.free.push(id);
    }
  }

  /// The free slots of `class`.
  pub fn free(&self, class: usize) -> u16 {
    self.classes.get(class).map_or(0, |model| {
      u16::try_from(model.free.len()).unwrap_or(u16::MAX)
    })
  }

  /// The slot size of `class`.
  pub fn size(&self, class: usize) -> usize {
    self.classes.get(class).map_or(0, |model| model.size)
  }

  /// The exhaustion fallbacks of `class` the heap served.
  pub fn fallbacks(&self, class: usize) -> u32 {
    self.fallbacks.get(class).copied().unwrap_or(0)
  }

  /// The oversize requests the heap served.
  pub fn oversize(&self) -> u32 {
    self.oversize
  }
}

/// The lease's window, exactly as `data`, `head` and `cap` have it.
pub fn check_window(
  lease: &SlabLease,
  data: &VecDeque<u8>,
  head: usize,
  cap: usize,
) -> Result<(), String> {
  let (front, back) = data.as_slices();
  let got = lease.data();
  if got.len() != data.len()
    || got.get(..front.len()) != Some(front)
    || got.get(front.len()..) != Some(back)
  {
    let first = got.iter().zip(data.iter()).position(|(a, b)| a != b);
    return Err(format!(
      "data differs: {} bytes, the model's {}, first difference at {first:?}",
      got.len(),
      data.len()
    ));
  }
  let end = head + data.len();
  let window = (
    lease.len(),
    lease.is_empty(),
    lease.capacity(),
    lease.spare_len(),
  );
  let model = (data.len(), data.is_empty(), cap, cap.saturating_sub(end));
  if window != model {
    return Err(format!(
      "(len, is_empty, capacity, spare_len) is {window:?}, the model's {model:?}"
    ));
  }
  Ok(())
}
