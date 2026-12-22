//! Reference model for [`ScratchSlab`], shared by `tests/scratch_model.rs` and
//! `fuzz/fuzz_targets/scratch_scope.rs`.

use std::mem;

use memslab::{ScratchBusy, ScratchGuard, ScratchSlab};

/// One operation against a [`ScratchSlab`] and its model.
#[derive(Clone, Debug)]
pub enum ScratchOp {
  /// Open `slab.scope()` and execute `(len, fill_byte)` takes.
  Scope(Vec<(usize, u8)>),
  /// Open `slab.get_mut()` and apply `(offset, byte)` writes.
  GetMut(Vec<(usize, u8)>),
  /// Borrow through `slab.try_borrow()`, optionally check busy borrow, run
  /// inner scopes, optionally read via `Deref`, optionally write via
  /// `DerefMut`, run one more scope unless it is empty, and either drop or
  /// forget the guard.
  Guard {
    scopes: Vec<Vec<(usize, u8)>>,
    read_deref: bool,
    writes: Vec<(usize, u8)>,
    scope_after: Vec<(usize, u8)>,
    try_busy: bool,
    forget: bool,
  },
  /// Toggle `with_wipe(on)`.
  WithWipe(bool),
}

/// Runs a [`ScratchSlab`] in lockstep with a reference byte buffer and mark.
pub struct ScratchModel {
  slab: Option<ScratchSlab>,
  buf: Vec<u8>,
  len: usize,
  mark: usize,
  wipe: bool,
  /// Whether `wipe` has been continuously `true` since construction (S0).
  s0_clean: bool,
  /// Whether a guard was `mem::forget`ted, leaving the `RefCell` borrowed.
  borrowed_forever: bool,
}

impl ScratchModel {
  /// Creates a new slab and model of `len` bytes with the given initial wipe
  /// setting.
  pub fn new(len: usize, wipe: bool) -> Self {
    let slab = ScratchSlab::new(len)
      .expect("scratch allocation succeeds")
      .with_wipe(wipe);
    Self {
      slab: Some(slab),
      buf: vec![0; len],
      len,
      mark: 0,
      wipe,
      s0_clean: wipe,
      borrowed_forever: false,
    }
  }

  /// Applies `op` and verifies visible bytes, `len`, `is_empty`, `remaining`,
  /// busy refusals, and S0.
  pub fn apply(&mut self, op: &ScratchOp) -> Result<(), String> {
    match op {
      ScratchOp::Scope(takes) => self.run_scope(takes),
      ScratchOp::GetMut(writes) => self.run_get_mut(writes),
      ScratchOp::Guard {
        scopes,
        read_deref,
        writes,
        scope_after,
        try_busy,
        forget,
      } => self.run_guard(scopes, *read_deref, writes, scope_after, *try_busy, *forget),
      ScratchOp::WithWipe(on) => {
        let slab = self.slab.take().expect("slab is present");
        self.slab = Some(slab.with_wipe(*on));
        self.wipe = *on;
        if !*on {
          self.s0_clean = false;
        }
        Ok(())
      }
    }
  }

  /// Verifies the full buffer at the end of a script via `get_mut()`.
  pub fn finish(mut self) -> Result<(), String> {
    self.run_get_mut(&[])
  }

  fn check_s0_if_clean(&self) -> Result<(), String> {
    if self.s0_clean && self.buf.iter().any(|&b| b != 0) {
      return Err("model bug: s0_clean true while model buffer is non-zero".into());
    }
    Ok(())
  }

  fn run_scope(&mut self, takes: &[(usize, u8)]) -> Result<(), String> {
    if self.wipe {
      self.buf[..self.mark].fill(0);
    }
    self.mark = 0;
    self.check_s0_if_clean()?;

    let slab = self.slab.as_mut().expect("slab is present");
    if slab.len() != self.len || slab.is_empty() != (self.len == 0) {
      return Err(format!("slab len/is_empty mismatch: {}", slab.len()));
    }

    let mut scope = slab.scope();
    let mut taken = 0_usize;
    for &(n, fill) in takes {
      let remaining = self.len - taken;
      if scope.remaining() != remaining {
        return Err(format!(
          "scope.remaining() = {}, expected {remaining}",
          scope.remaining()
        ));
      }
      match scope.take(n) {
        Some(slice) => {
          if n > remaining {
            return Err(format!("take({n}) succeeded with {remaining} remaining"));
          }
          if self.s0_clean && slice.iter().any(|&b| b != 0) {
            return Err("S0 violated in scope::take".into());
          }
          let expected = &self.buf[taken..taken + n];
          if slice != expected {
            return Err(format!("scope slice mismatch at {taken}..{}", taken + n));
          }
          slice.fill(fill);
          self.buf[taken..taken + n].fill(fill);
          taken += n;
          self.mark = self.mark.max(taken);
        }
        None => {
          if n <= remaining {
            return Err(format!("take({n}) refused with {remaining} remaining"));
          }
          if scope.remaining() != remaining {
            return Err("refused take changed remaining()".into());
          }
        }
      }
    }
    Ok(())
  }

  fn run_get_mut(&mut self, writes: &[(usize, u8)]) -> Result<(), String> {
    if self.wipe {
      self.buf[..self.mark].fill(0);
    }
    self.mark = self.len;
    self.check_s0_if_clean()?;

    let slab = self.slab.as_mut().expect("slab is present");
    let slice = slab.get_mut();
    if self.s0_clean && slice.iter().any(|&b| b != 0) {
      return Err("S0 violated in get_mut".into());
    }
    if slice != &self.buf[..] {
      return Err("get_mut slice mismatch".into());
    }
    if self.len > 0 {
      for &(pos, byte) in writes {
        let idx = pos % self.len;
        slice[idx] = byte;
        self.buf[idx] = byte;
      }
    }
    Ok(())
  }

  fn run_guard(
    &mut self,
    scopes: &[Vec<(usize, u8)>],
    read_deref: bool,
    writes: &[(usize, u8)],
    scope_after: &[(usize, u8)],
    try_busy: bool,
    forget: bool,
  ) -> Result<(), String> {
    let slab = self.slab.as_ref().expect("slab is present");
    if self.borrowed_forever {
      if slab.try_borrow().unwrap_err() != ScratchBusy {
        return Err("expected ScratchBusy after forgotten guard".into());
      }
      return Ok(());
    }

    if self.wipe {
      self.buf[..self.mark].fill(0);
    }
    self.check_s0_if_clean()?;

    let mut guard = slab
      .try_borrow()
      .map_err(|e| format!("unexpected borrow error: {e}"))?;
    // `slab.len()`, `is_empty()`, and `Debug` must all work under a live guard.
    if slab.len() != self.len || slab.is_empty() != (self.len == 0) {
      return Err("len/is_empty mismatch under live guard".into());
    }
    let _ = format!("{slab:?}");

    if self.s0_clean && guard.iter().any(|&b| b != 0) {
      return Err("S0 violated in try_borrow".into());
    }
    if *guard != self.buf[..] {
      return Err("guard deref mismatch on borrow".into());
    }

    if try_busy && slab.try_borrow().unwrap_err() != ScratchBusy {
      return Err("second try_borrow did not return ScratchBusy".into());
    }

    // How far the guard's writes reach since they were last wiped.
    let mut extent = 0_usize;
    for takes in scopes {
      run_guard_scope(
        &mut guard,
        &mut self.buf,
        &mut extent,
        self.wipe,
        self.s0_clean,
        takes,
      )?;
    }

    if read_deref && *guard != self.buf[..] {
      return Err("guard deref mismatch after scopes".into());
    }

    if !writes.is_empty() {
      extent = self.len;
      let slice = &mut *guard;
      if self.len > 0 {
        for &(pos, byte) in writes {
          let idx = pos % self.len;
          slice[idx] = byte;
          self.buf[idx] = byte;
        }
      }
    }

    if !scope_after.is_empty() {
      run_guard_scope(
        &mut guard,
        &mut self.buf,
        &mut extent,
        self.wipe,
        self.s0_clean,
        scope_after,
      )?;
    }

    if forget {
      mem::forget(guard);
      self.mark = self.len;
      self.borrowed_forever = true;
    } else {
      drop(guard);
      if self.wipe {
        self.buf[..extent].fill(0);
        self.mark = 0;
      } else {
        self.mark = extent;
      }
    }
    Ok(())
  }
}

/// Opens one scope on `guard` and runs `takes` in it, with `buf` in lockstep.
/// `extent` is how far the guard's writes reach since they were last wiped.
fn run_guard_scope(
  guard: &mut ScratchGuard<'_>,
  buf: &mut [u8],
  extent: &mut usize,
  wipe: bool,
  s0_clean: bool,
  takes: &[(usize, u8)],
) -> Result<(), String> {
  if wipe {
    buf[..*extent].fill(0);
    *extent = 0;
  }
  let mut scope = guard.scope();
  let mut taken = 0_usize;
  for &(n, fill) in takes {
    let remaining = buf.len() - taken;
    if scope.remaining() != remaining {
      return Err("guard scope remaining mismatch".into());
    }
    match scope.take(n) {
      Some(slice) => {
        if n > remaining {
          return Err("guard scope take succeeded past remaining".into());
        }
        if s0_clean && slice.iter().any(|&b| b != 0) {
          return Err("S0 violated in a guard's scope::take".into());
        }
        let expected = &mut buf[taken..taken + n];
        if slice != expected {
          return Err("guard scope slice mismatch".into());
        }
        slice.fill(fill);
        expected.fill(fill);
        taken += n;
        *extent = (*extent).max(taken);
      }
      None => {
        if n <= remaining {
          return Err("guard scope take refused within remaining".into());
        }
      }
    }
  }
  Ok(())
}
