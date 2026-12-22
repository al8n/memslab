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

/// Runs a [`ScratchSlab`] in lockstep with the bytes its contract promises.
///
/// The model keeps no mark. With the wipe on, every access opens on zeros, so
/// the model clears its whole buffer there. How little the slab really wipes is
/// for the unit tests to pin.
pub struct ScratchModel {
  slab: Option<ScratchSlab>,
  buf: Vec<u8>,
  len: usize,
  wipe: bool,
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
      wipe,
      borrowed_forever: false,
    }
  }

  /// Applies `op` and verifies visible bytes, `len`, `is_empty`, `remaining`,
  /// busy refusals, and that the wipe opens every access on zeros.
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
        // Turned on, it wipes everything. Turned off, it runs the wipe that is
        // due, and nothing else was left. Unchanged, it does nothing.
        if *on != self.wipe {
          self.buf.fill(0);
        }
        self.wipe = *on;
        Ok(())
      }
    }
  }

  /// Verifies the full buffer at the end of a script via `get_mut()`.
  pub fn finish(mut self) -> Result<(), String> {
    self.run_get_mut(&[])
  }

  /// What every access does first when the wipe is on.
  fn open(&mut self) {
    if self.wipe {
      self.buf.fill(0);
    }
  }

  fn run_scope(&mut self, takes: &[(usize, u8)]) -> Result<(), String> {
    self.open();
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
          if self.wipe && slice.iter().any(|&b| b != 0) {
            return Err("scope::take is not zero with the wipe on".into());
          }
          let expected = &self.buf[taken..taken + n];
          if slice != expected {
            return Err(format!("scope slice mismatch at {taken}..{}", taken + n));
          }
          slice.fill(fill);
          self.buf[taken..taken + n].fill(fill);
          taken += n;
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
    self.open();
    let slab = self.slab.as_mut().expect("slab is present");
    let slice = slab.get_mut();
    if self.wipe && slice.iter().any(|&b| b != 0) {
      return Err("get_mut is not zero with the wipe on".into());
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
    if self.borrowed_forever {
      let slab = self.slab.as_ref().expect("slab is present");
      if slab.try_borrow().unwrap_err() != ScratchBusy {
        return Err("expected ScratchBusy after forgotten guard".into());
      }
      return Ok(());
    }

    self.open();
    let slab = self.slab.as_ref().expect("slab is present");
    let mut guard = slab
      .try_borrow()
      .map_err(|e| format!("unexpected borrow error: {e}"))?;
    // `slab.len()`, `is_empty()`, and `Debug` must all work under a live guard.
    if slab.len() != self.len || slab.is_empty() != (self.len == 0) {
      return Err("len/is_empty mismatch under live guard".into());
    }
    let _ = format!("{slab:?}");

    if self.wipe && guard.iter().any(|&b| b != 0) {
      return Err("try_borrow is not zero with the wipe on".into());
    }
    if *guard != self.buf[..] {
      return Err("guard deref mismatch on borrow".into());
    }

    if try_busy && slab.try_borrow().unwrap_err() != ScratchBusy {
      return Err("second try_borrow did not return ScratchBusy".into());
    }

    for takes in scopes {
      run_guard_scope(&mut guard, &mut self.buf, self.wipe, takes)?;
    }

    if read_deref && *guard != self.buf[..] {
      return Err("guard deref mismatch after scopes".into());
    }

    if !writes.is_empty() {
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
      run_guard_scope(&mut guard, &mut self.buf, self.wipe, scope_after)?;
    }

    if forget {
      mem::forget(guard);
      self.borrowed_forever = true;
    } else {
      drop(guard);
    }
    Ok(())
  }
}

/// Opens one scope on `guard` and runs `takes` in it, with `buf` in lockstep.
fn run_guard_scope(
  guard: &mut ScratchGuard<'_>,
  buf: &mut [u8],
  wipe: bool,
  takes: &[(usize, u8)],
) -> Result<(), String> {
  if wipe {
    buf.fill(0);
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
        if wipe && slice.iter().any(|&b| b != 0) {
          return Err("a guard's scope::take is not zero with the wipe on".into());
        }
        let expected = &mut buf[taken..taken + n];
        if slice != expected {
          return Err("guard scope slice mismatch".into());
        }
        slice.fill(fill);
        expected.fill(fill);
        taken += n;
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
