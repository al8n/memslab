//! The slab pool's reference model (design §2.5): one LIFO free stack per
//! class, which starts `[slots - 1, ..., 1, 0]`; the fallback table, with
//! `Oversize`'s limit as the pool's ceiling; the fallback counters; and §6.1's P11 peak,
//! checked at each pop. Plain Rust, with no proptest, so `fuzz/` includes it
//! too.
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
  /// The ids `0..peak` have been popped at least once (§6.1's P11).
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
  /// class, the oversize row of §2.5's table.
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

  /// `checkout_class(class)`: a pop, or the exhaustion row of §2.5's table.
  pub fn checkout_class(&mut self, class: usize) -> Expect {
    let falls_back = matches!(self.fallback, HeapFallback::OversizeAndExhausted);
    let max_heap_len = self.max_heap_len;
    let Some(model) = self.classes.get_mut(class) else {
      return Expect::NoSuchClass { class };
    };
    let size = model.size;
    if let Some(id) = model.free.pop() {
      // §6.1's P11: an id popped for the first time is the next one up.
      if id >= model.peak {
        assert_eq!(
          id, model.peak,
          "P11: class {class} first popped slot {id} out of order"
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
