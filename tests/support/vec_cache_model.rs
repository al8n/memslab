//! Reference model for [`LocalVecCache`] and [`InFlightVec`], shared by
//! `tests/vec_cache_model.rs` and `fuzz/fuzz_targets/vec_cache_ops.rs`.

use memslab::{InFlightVec, LocalVecCache, Recycled, VecCacheConfig};

/// One operation against a [`LocalVecCache`] and its model.
#[derive(Clone, Debug)]
pub enum VecCacheOp {
  /// `cache.take()`.
  Take,
  /// Write `len` copies of `byte` into the spare capacity of live `Vec` `index`.
  WriteSpare { index: usize, len: usize, byte: u8 },
  /// Grow live `Vec` `index` by `extra` bytes (may push capacity past `accept_max`).
  Grow { index: usize, extra: usize },
  /// Clear and `shrink_to_fit()` live `Vec` `index`.
  ShrinkToFit { index: usize },
  /// Wrap live `Vec` `index` into an [`InFlightVec`].
  Hold { index: usize },
  /// Complete in-flight holder `index` back into a live `Vec`.
  Complete { index: usize },
  /// Recycle live `Vec` `index` back into the cache.
  Recycle { index: usize },
  /// Build a foreign `Vec` with `capacity`, fill `len` bytes, and recycle it.
  RecycleForeign {
    capacity: usize,
    len: usize,
    byte: u8,
  },
}

struct HeldMeta {
  holder: InFlightVec,
  ptr: usize,
  len: usize,
  cap: usize,
  bytes: Vec<u8>,
}

/// Runs a [`LocalVecCache`] in lockstep with a LIFO stack of block addresses
/// and refusal counters.
pub struct VecCacheModel {
  cache: LocalVecCache,
  config: VecCacheConfig,
  accept_max: usize,
  stack_addrs: Vec<usize>,
  live: Vec<Vec<u8>>,
  held: Vec<HeldMeta>,
  misses: u64,
  full: u64,
  undersized: u64,
  oversized: u64,
}

impl VecCacheModel {
  /// Builds the cache and records its exact initial LIFO stack and `accept_max`.
  pub fn new(config: VecCacheConfig) -> Self {
    let cache = LocalVecCache::new(config).expect("valid config builds");
    let mut initial = Vec::with_capacity(config.count());
    let mut built_max = config.capacity();
    for _ in 0..config.count() {
      let v = cache.take().expect("fresh cache has count elements");
      built_max = built_max.max(v.capacity());
      initial.push(v);
    }
    // `initial` popped top-first; pushing in reverse restores the exact
    // initial LIFO stack order with `initial[0]` back on top.
    let mut stack_addrs = Vec::with_capacity(config.count());
    for v in initial.into_iter().rev() {
      stack_addrs.push(v.as_ptr().addr());
      assert_eq!(cache.recycle(v), Recycled::Cached);
    }
    let accept_max = config.max_capacity().max(built_max);
    assert_eq!(cache.accept_max(), accept_max);
    Self {
      cache,
      config,
      accept_max,
      stack_addrs,
      live: Vec::new(),
      held: Vec::new(),
      misses: 0,
      full: 0,
      undersized: 0,
      oversized: 0,
    }
  }

  /// Applies `op` and verifies V1–V4.
  pub fn apply(&mut self, op: &VecCacheOp) -> Result<(), String> {
    match *op {
      VecCacheOp::Take => self.run_take()?,
      VecCacheOp::WriteSpare { index, len, byte } => self.run_write_spare(index, len, byte)?,
      VecCacheOp::Grow { index, extra } => self.run_grow(index, extra),
      VecCacheOp::ShrinkToFit { index } => self.run_shrink(index),
      VecCacheOp::Hold { index } => self.run_hold(index)?,
      VecCacheOp::Complete { index } => self.run_complete(index)?,
      VecCacheOp::Recycle { index } => self.run_recycle(index)?,
      VecCacheOp::RecycleForeign {
        capacity,
        len,
        byte,
      } => self.run_recycle_foreign(capacity, len, byte)?,
    }
    self.check_stats()
  }

  /// Completes every remaining [`InFlightVec`] (so miri and LSan see zero leaks)
  /// and verifies stats.
  pub fn finish(mut self) -> Result<(), String> {
    while !self.held.is_empty() {
      self.run_complete(0)?;
    }
    self.check_stats()
  }

  fn check_stats(&self) -> Result<(), String> {
    let stats = self.cache.stats();
    if stats.cached() != self.stack_addrs.len() {
      return Err(format!(
        "cached() = {}, expected {}",
        stats.cached(),
        self.stack_addrs.len()
      ));
    }
    if stats.misses() != self.misses
      || stats.full() != self.full
      || stats.undersized() != self.undersized
      || stats.oversized() != self.oversized
    {
      return Err(format!(
        "stats mismatch: got ({}, {}, {}, {}), expected ({}, {}, {}, {})",
        stats.misses(),
        stats.full(),
        stats.undersized(),
        stats.oversized(),
        self.misses,
        self.full,
        self.undersized,
        self.oversized
      ));
    }
    Ok(())
  }

  fn run_take(&mut self) -> Result<(), String> {
    let expected_addr = self.stack_addrs.pop();
    match (self.cache.take(), expected_addr) {
      (Some(v), Some(addr)) => {
        if !v.is_empty() {
          return Err(format!("V2 violated: taken vec has len {}", v.len()));
        }
        if v.capacity() < self.config.capacity() || v.capacity() > self.accept_max {
          return Err(format!(
            "V2 violated: capacity {} outside [{}, {}]",
            v.capacity(),
            self.config.capacity(),
            self.accept_max
          ));
        }
        if v.as_ptr().addr() != addr {
          return Err(format!(
            "V1 violated: LIFO expected addr {addr:#x}, got {:#x}",
            v.as_ptr().addr()
          ));
        }
        self.live.push(v);
        Ok(())
      }
      (None, None) => {
        self.misses += 1;
        Ok(())
      }
      (Some(_), None) => Err("take succeeded when model stack was empty".into()),
      (None, Some(_)) => Err("take returned None when model stack was non-empty".into()),
    }
  }

  fn run_write_spare(&mut self, index: usize, len: usize, byte: u8) -> Result<(), String> {
    if self.live.is_empty() {
      return Ok(());
    }
    let idx = index % self.live.len();
    let v = &mut self.live[idx];
    let spare = v.capacity() - v.len();
    let write_len = len.min(spare);
    let before_addr = v.as_ptr().addr();
    let before_cap = v.capacity();
    v.resize(v.len() + write_len, byte);
    if v.as_ptr().addr() != before_addr || v.capacity() != before_cap {
      return Err("writing within spare reallocated".into());
    }
    Ok(())
  }

  fn run_grow(&mut self, index: usize, extra: usize) {
    if self.live.is_empty() {
      return;
    }
    let idx = index % self.live.len();
    let v = &mut self.live[idx];
    if extra > 0 {
      let _ = v.try_reserve(extra);
    }
  }

  fn run_shrink(&mut self, index: usize) {
    if self.live.is_empty() {
      return;
    }
    let idx = index % self.live.len();
    let v = &mut self.live[idx];
    v.clear();
    v.shrink_to_fit();
  }

  fn run_hold(&mut self, index: usize) -> Result<(), String> {
    if self.live.is_empty() {
      return Ok(());
    }
    let idx = index % self.live.len();
    let v = self.live.remove(idx);
    let ptr = v.as_ptr().addr();
    let len = v.len();
    let cap = v.capacity();
    let bytes = v.clone();
    let holder = InFlightVec::new(v);
    if holder.as_ptr().addr() != ptr || holder.len() != len || holder.is_empty() != (len == 0) {
      return Err("InFlightVec::new changed ptr/len/is_empty".into());
    }
    self.held.push(HeldMeta {
      holder,
      ptr,
      len,
      cap,
      bytes,
    });
    Ok(())
  }

  fn run_complete(&mut self, index: usize) -> Result<(), String> {
    if self.held.is_empty() {
      return Ok(());
    }
    let idx = index % self.held.len();
    let meta = self.held.remove(idx);
    let v = meta.holder.complete();
    if v.as_ptr().addr() != meta.ptr
      || v.len() != meta.len
      || v.capacity() != meta.cap
      || v != meta.bytes
    {
      return Err("InFlightVec::complete altered the Vec".into());
    }
    self.live.push(v);
    Ok(())
  }

  fn recycle_checked(&mut self, v: Vec<u8>) -> Result<(), String> {
    let cap = v.capacity();
    let addr = v.as_ptr().addr();
    let expected = if cap < self.config.capacity() {
      self.undersized += 1;
      Recycled::Undersized
    } else if cap > self.accept_max {
      self.oversized += 1;
      Recycled::Oversized
    } else if self.stack_addrs.len() == self.config.count() {
      self.full += 1;
      Recycled::Full
    } else {
      self.stack_addrs.push(addr);
      Recycled::Cached
    };
    let got = self.cache.recycle(v);
    if got != expected {
      return Err(format!(
        "V3 violated: recycle got {got:?}, expected {expected:?} (cap={cap}, range=[{}, {}], stack={}/{})",
        self.config.capacity(),
        self.accept_max,
        self.stack_addrs.len(),
        self.config.count()
      ));
    }
    Ok(())
  }

  fn run_recycle(&mut self, index: usize) -> Result<(), String> {
    if self.live.is_empty() {
      return Ok(());
    }
    let idx = index % self.live.len();
    let v = self.live.remove(idx);
    self.recycle_checked(v)
  }

  fn run_recycle_foreign(&mut self, capacity: usize, len: usize, byte: u8) -> Result<(), String> {
    let mut v = Vec::new();
    if capacity > 0 && v.try_reserve_exact(capacity).is_err() {
      return Ok(());
    }
    let fill = len.min(v.capacity());
    v.resize(fill, byte);
    self.recycle_checked(v)
  }
}
