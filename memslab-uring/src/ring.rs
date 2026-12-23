//! The ring as a program sees it.

use core::{
  marker::PhantomData,
  sync::atomic::{AtomicU32, Ordering},
  time::Duration,
};
use std::{
  os::fd::{AsFd, BorrowedFd, OwnedFd},
  sync::Arc,
};

use memslab::LocalSlabPool;
use rustix::io::write;

use crate::{
  config::RingConfig,
  driver::{Driver, Happened},
  error::{Refused, SetupError, SubmitError, TurnError, UnknownSocket},
  kernel::linux::Linux,
  ops::Key,
};

/// A socket of one ring: a name for its place in the ring's table.
///
/// It is dead as soon as the socket is closed. A dead one is refused, also when
/// another socket has the place by then.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Socket {
  ring: u32,
  key: Key,
}

/// An operation of one ring: a name for its place in the ring's table.
///
/// It is dead once the operation's last event was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OpId {
  ring: u32,
  key: Key,
}

/// How long a [`turn`](Ring::turn) waits, and for how many completions.
///
/// Completions that nobody has read yet count too. A wait for more than one
/// always has a time limit: see [`batch`](Self::batch).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wait {
  count: u32,
  /// `None` is no limit. Only a count of 0 or 1 comes without one.
  within: Option<Duration>,
}

impl Wait {
  /// Does not wait.
  #[inline]
  pub const fn now() -> Self {
    Self {
      count: 0,
      within: None,
    }
  }

  /// Waits for one completion, however long that takes.
  #[inline]
  pub const fn forever() -> Self {
    Self {
      count: 1,
      within: None,
    }
  }

  /// Waits for one completion, but no longer than `within`.
  #[inline]
  pub const fn up_to(within: Duration) -> Self {
    Self {
      count: 1,
      within: Some(within),
    }
  }

  /// Waits for `count` completions, but no longer than `within`.
  ///
  /// This wait can last all of its time, even if a [`Waker`] wakes the ring: a
  /// wake is one completion, and the wait goes on for the others. So choose a
  /// time that a wake can bear.
  ///
  /// From Linux 6.13 on, one turn collects no more than 20 completions, or
  /// `count` if that is more. The rest come with the next turns. So a large count
  /// makes sense with a time of zero too. Then the turn does not wait.
  #[inline]
  pub const fn batch(count: u32, within: Duration) -> Self {
    Self {
      count,
      within: Some(within),
    }
  }

  #[inline]
  pub(crate) const fn count(&self) -> u32 {
    self.count
  }

  #[inline]
  pub(crate) const fn within(&self) -> Option<Duration> {
    self.within
  }
}

impl OpId {
  /// Names the operation that has the place of `socket`. For the proof that a
  /// cancel cannot panic, as long as nothing else makes a name.
  #[doc(hidden)]
  #[inline]
  pub const fn __at_the_place_of(socket: Socket) -> Self {
    Self {
      ring: socket.ring,
      key: socket.key,
    }
  }
}

/// Something that has happened to a ring.
#[derive(Debug)]
#[non_exhaustive]
pub enum Event {
  /// A socket is closed. Every operation on it had its last event before.
  Closed {
    /// The number given to [`close`](Ring::close).
    token: u64,
  },
  /// A [`Waker`] has woken the ring, once or several times.
  Woken,
}

/// Wakes a ring from any thread.
///
/// A wake is not lost: it ends the ring's current wait, or the next one. Only a
/// [`batch`](Wait::batch) goes on, until its time is over or its count is
/// reached. The ring then reports one [`Event::Woken`], however many wakes came
/// before it. A wake after the ring is gone does nothing.
#[derive(Clone, Debug)]
pub struct Waker(Arc<OwnedFd>);

impl Waker {
  /// Wakes the ring. This is one system call, which never waits.
  #[inline]
  pub fn wake(&self) {
    // The one error that can come says that the counter is full. Then the ring
    // has been woken often enough.
    let _ = write(self.0.as_fd(), &1_u64.to_ne_bytes());
  }
}

/// What a ring has counted since it was created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RingStats {
  /// The entries that the kernel has at the moment: those of operations, and a
  /// few of the ring's own.
  pub in_kernel: u32,
  /// The completions that named nothing in flight. Each was ignored. A kernel
  /// that keeps its word sends none.
  pub strays: u64,
}

/// An io_uring instance for one thread, with its operations and sockets.
///
/// The ring belongs to the thread that creates it, and cannot leave it.
///
/// ```no_run
/// use memslab::{LocalSlabPool, PoolConfig};
/// use memslab_uring::{Event, Ring, RingConfig, Wait};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let pool = LocalSlabPool::new(PoolConfig::new())?;
/// let mut ring = Ring::new(&RingConfig::new(1024, 512), &pool)?;
/// let waker = ring.waker();
/// std::thread::spawn(move || waker.wake());
/// loop {
///   ring.turn(Wait::forever())?;
///   while let Some(event) = ring.next_event() {
///     if let Event::Woken = event {
///       return Ok(());
///     }
///   }
/// }
/// # }
/// ```
///
/// # Dropping a ring
///
/// The drop cancels everything, and waits for that at most one second. What the
/// kernel still uses then is leaked, never freed. [`finish`](Self::finish) lets
/// the caller wait longer, or decide.
#[derive(Debug)]
pub struct Ring {
  driver: Driver<Linux>,
  /// The number that this ring's handles carry.
  number: u32,
  /// The kernel takes entries from the creating thread alone, so the ring is
  /// neither `Send` nor `Sync`.
  _not_send: PhantomData<*const ()>,
}

/// The number of the next ring.
static NEXT: AtomicU32 = AtomicU32::new(0);

impl Ring {
  /// Creates a ring on the calling thread, which alone can use it. Everything
  /// that the ring will ever need is allocated here.
  ///
  /// `rx` is the pool that the receive buffers will come from.
  ///
  /// The kernel can run operations on worker threads of its own. No operation of
  /// a ring needs one, so the ring allows at most one of each of the two kinds,
  /// on the processors that this thread may use. **These two settings belong to
  /// the thread:** they hold for every io_uring instance that it uses, also for
  /// one of another library.
  ///
  /// # Errors
  ///
  /// Says what the kernel lacks or forbids, or which number of the
  /// configuration does not fit.
  #[inline]
  pub fn new(config: &RingConfig, rx: &LocalSlabPool) -> Result<Self, SetupError> {
    let sizes = config
      .resolve(rx.classes().len())
      .map_err(SetupError::Config)?;
    Ok(Self {
      driver: Driver::new(Linux, &sizes)?,
      number: NEXT.fetch_add(1, Ordering::Relaxed),
      _not_send: PhantomData,
    })
  }

  /// Gives a socket a place in the ring. From now on the ring owns its
  /// descriptor.
  ///
  /// # Errors
  ///
  /// [`SubmitError::Full`] if every place is taken. The refusal gives the
  /// descriptor back.
  #[inline]
  pub fn adopt(&mut self, fd: OwnedFd) -> Result<Socket, Refused<OwnedFd>> {
    match self.driver.adopt(fd) {
      Ok(key) => Ok(Socket {
        ring: self.number,
        key,
      }),
      Err(fd) => Err(Refused::new(SubmitError::Full, fd)),
    }
  }

  /// The descriptor of an open socket, to set its options.
  #[inline]
  pub fn descriptor(&self, socket: Socket) -> Option<BorrowedFd<'_>> {
    if socket.ring != self.number {
      return None;
    }
    self.driver.descriptor(socket.key).map(AsFd::as_fd)
  }

  /// Closes a socket. The handle is dead at once.
  ///
  /// The operations on it are cancelled, and each still has its last event. The
  /// descriptor is closed when the kernel is done with the last of them.
  /// [`Event::Closed`] comes after all of them, and carries `token`.
  ///
  /// # Errors
  ///
  /// [`UnknownSocket`] if the handle names no open socket of this ring.
  #[inline]
  pub fn close(&mut self, socket: Socket, token: u64) -> Result<(), UnknownSocket> {
    if socket.ring == self.number && self.driver.close(socket.key, token) {
      Ok(())
    } else {
      Err(UnknownSocket)
    }
  }

  /// Cancels an operation. Its last event still comes, and says how it ended.
  ///
  /// Returns `false` if that event was read already, or if the operation belongs
  /// to another ring.
  #[inline]
  pub fn cancel(&mut self, op: OpId) -> bool {
    op.ring == self.number && self.driver.cancel(op.key)
  }

  /// Hands the kernel everything that was asked for, waits as `wait` says, and
  /// collects what the kernel has finished. [`next_event`](Self::next_event)
  /// then reads it.
  ///
  /// It makes one system call, and one more for every full queue of
  /// submissions. With [`Wait::now`] it makes none at all if there is nothing to
  /// hand over and nothing to collect, so a program may call it in a loop.
  ///
  /// It can return early, without an event. It does not wait while there are
  /// events that no completion has to bring, such as those of operations that
  /// were cancelled before they began.
  ///
  /// # Errors
  ///
  /// [`TurnError::Refused`] if the kernel does not take the call. For want of
  /// memory nothing is lost, and the next turn asks again. Any other refusal is
  /// for good, and so is [`TurnError::Lost`].
  #[inline]
  pub fn turn(&mut self, wait: Wait) -> Result<(), TurnError> {
    self.driver.turn(wait)
  }

  /// Reads the next event, if there is one.
  ///
  /// It makes no system call, with two exceptions: it closes a socket whose last
  /// operation has ended, and it resets the counter behind the ring's
  /// [`Waker`]s.
  #[inline]
  pub fn next_event(&mut self) -> Option<Event> {
    loop {
      match self.driver.next()? {
        Happened::Closed { token } => return Some(Event::Closed { token }),
        Happened::Woken => return Some(Event::Woken),
        // No operation can be started yet.
        Happened::Went { .. } | Happened::Ended { .. } => {}
      }
    }
  }

  /// A handle that wakes this ring from any thread.
  #[inline]
  pub fn waker(&self) -> Waker {
    Waker(Arc::clone(self.driver.counter()))
  }

  /// What the ring has counted.
  #[inline]
  pub fn stats(&self) -> RingStats {
    RingStats {
      in_kernel: self.driver.in_kernel(),
      strays: self.driver.strays(),
    }
  }

  /// Cancels everything, waits until the kernel is done with it, and drops the
  /// ring. Events that were not read are dropped too.
  ///
  /// # Errors
  ///
  /// [`Unfinished`] if that takes longer than `within`. It gives the ring back.
  /// Every operation in it is cancelled, so a later call has less to wait for.
  #[expect(
    clippy::result_large_err,
    reason = "the error is the ring itself, and a ring allocates nothing"
  )]
  #[inline]
  pub fn finish(mut self, within: Duration) -> Result<(), Unfinished> {
    match self.driver.finish(within) {
      0 => Ok(()),
      in_kernel => Err(Unfinished {
        ring: self,
        in_kernel,
      }),
    }
  }
}

/// A ring that could not [`finish`](Ring::finish) in time.
#[derive(Debug, thiserror::Error)]
#[error("the kernel still has {in_kernel} entries of the ring")]
pub struct Unfinished {
  ring: Ring,
  in_kernel: u32,
}

impl Unfinished {
  /// How many entries the kernel still has.
  #[inline]
  pub const fn in_kernel(&self) -> u32 {
    self.in_kernel
  }

  /// The ring.
  #[inline]
  pub fn into_ring(self) -> Ring {
    self.ring
  }
}

#[cfg(test)]
mod tests;
