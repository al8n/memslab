#![doc = include_str!("../README.md")]
#![deny(unsafe_code, missing_docs)]

use std::{
  alloc::System,
  cell::Cell,
  fmt,
  hint::black_box,
  io::{self, Write as _},
  marker::PhantomData,
  process, thread,
};

// A capsule: the one `unsafe impl` of the crate.
#[allow(unsafe_code)]
mod forward;

/// An allocator that hands everything on to `A`, and knows which threads are sealed.
/// It does its work as the program's `#[global_allocator]`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sealable<A = System>(A);

impl Sealable {
  /// Over the system's allocator.
  #[inline]
  pub const fn system() -> Self {
    Self(System)
  }
}

impl<A> Sealable<A> {
  /// Over an allocator of your choice.
  #[inline]
  pub const fn over(allocator: A) -> Self {
    Self(allocator)
  }
}

/// What becomes of an allocation on a sealed thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnAllocation {
  /// It ends the process, with a line on the standard error output that says how many
  /// bytes were asked for.
  Abort,
  /// It is served, and [counted](Seal::count).
  Count,
}

/// [`Sealable`] is not the program's allocator, so nobody would see an allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotInstalled;

impl fmt::Display for NotInstalled {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("`Sealable` is not the global allocator of this program")
  }
}

impl std::error::Error for NotInstalled {}

/// What a thread may do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
  /// It allocates as it likes.
  Open,
  /// The next allocation shows that it comes by here.
  Probed,
  Sealed(OnAllocation),
}

thread_local! {
  static STATE: Cell<State> = const { Cell::new(State::Open) };
  /// The allocations that were counted, under any seal.
  static COUNT: Cell<u64> = const { Cell::new(0) };
}

/// Somebody asks for `size` bytes.
#[inline]
fn asked(size: usize) {
  // At the very end of a thread there is no seal any more.
  let state = STATE.try_with(Cell::get).unwrap_or(State::Open);
  if state != State::Open {
    noted(state, size);
  }
}

#[cold]
#[inline(never)]
fn noted(state: State, size: usize) {
  match state {
    State::Open => {}
    State::Probed => STATE.set(State::Open),
    // The panic itself is what somebody has to look at, and it needs memory for its
    // message.
    State::Sealed(_) if thread::panicking() => {}
    State::Sealed(OnAllocation::Count) => COUNT.set(COUNT.get().saturating_add(1)),
    State::Sealed(OnAllocation::Abort) => {
      // Not again, whatever the next line does.
      STATE.set(State::Open);
      let _ = writeln!(io::stderr(), "a sealed thread allocates: {size} bytes");
      process::abort();
    }
  }
}

/// Seals this thread, until the [`Seal`] is dropped.
///
/// # Errors
///
/// [`NotInstalled`] if [`Sealable`] is not the program's allocator. It finds that out by
/// an allocation, the last one that is free.
pub fn seal(on_allocation: OnAllocation) -> Result<Seal, NotInstalled> {
  let before = STATE.replace(State::Probed);
  drop(black_box(Box::new(0_u8)));
  if STATE.get() == State::Probed {
    STATE.set(before);
    return Err(NotInstalled);
  }
  STATE.set(State::Sealed(on_allocation));
  Ok(Seal {
    before,
    counted: COUNT.get(),
    thread: PhantomData,
  })
}

/// Runs `f`, which may allocate also on a sealed thread.
///
/// It is for a call that cannot do without, such as a TLS handshake. Afterwards the
/// thread is sealed as it was, also if `f` panics.
#[inline]
pub fn exempt<R>(f: impl FnOnce() -> R) -> R {
  let _back = Back(STATE.replace(State::Open));
  f()
}

/// Puts a thread's state back.
struct Back(State);

impl Drop for Back {
  #[inline]
  fn drop(&mut self) {
    STATE.set(self.0);
  }
}

/// This thread is sealed for as long as this lives.
///
/// A thread that is sealed already can be sealed once more. The seal inside is to be
/// dropped first. Then the one around it holds again.
#[must_use = "the thread is open again when the seal is dropped"]
#[derive(Debug)]
pub struct Seal {
  /// What the thread was before.
  before: State,
  /// The count at the start.
  counted: u64,
  /// A seal stays on its thread.
  thread: PhantomData<*const ()>,
}

impl Seal {
  /// How many allocations there were since the start of this seal, as far as they were
  /// to be [counted](OnAllocation::Count).
  #[inline]
  pub fn count(&self) -> u64 {
    COUNT.get().saturating_sub(self.counted)
  }
}

impl Drop for Seal {
  #[inline]
  fn drop(&mut self) {
    STATE.set(self.before);
  }
}
