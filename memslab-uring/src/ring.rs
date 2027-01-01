//! The ring as a program sees it.

use core::{
  marker::PhantomData,
  net::SocketAddr,
  sync::atomic::{AtomicU32, Ordering},
  time::Duration,
};
use std::{
  net::Shutdown,
  os::fd::{AsFd, BorrowedFd, OwnedFd},
  sync::Arc,
};

use memslab::{LocalSlabPool, SizeClass, SlabLease};
use rustix::io::write;

use crate::{
  config::RingConfig,
  driver::{Driver, Happened},
  error::{OsError, Refused, SetupError, ShutdownError, SubmitError, TurnError, UnknownSocket},
  kernel::linux::Linux,
  ops::Key,
  sends::TxBuf,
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

/// Received bytes, in a slot of the receive pool.
///
/// Whoever has it can read the bytes, change them in place, and keep them for as
/// long as they like. Afterwards the slot goes one of these ways:
///
/// - [`Ring::recycle`] gives it back to the kernel. That is the fast way, on
///   which the pool has no part.
/// - [`Ring::send`] sends the bytes on, and then recycles the slot.
/// - Dropped, it goes back to the pool. The ring's next turn lends the kernel a
///   free slot instead.
/// - [`into_lease`](Self::into_lease) makes it a lease like any other.
///
/// While it is kept, the kernel gets another slot in its place, as long as the
/// pool has one.
#[derive(Debug)]
pub struct RxBuf {
  lease: SlabLease,
  /// The number of the ring that has received it.
  ring: u32,
}

impl RxBuf {
  #[inline]
  pub(crate) const fn new(lease: SlabLease, ring: u32) -> Self {
    Self { lease, ring }
  }

  /// The number of the ring that received this buffer.
  #[inline]
  pub(crate) const fn ring(&self) -> u32 {
    self.ring
  }

  /// The bytes. There is at least one.
  #[inline]
  pub fn data(&self) -> &[u8] {
    self.lease.data()
  }

  /// The bytes, writable in place.
  #[inline]
  pub fn data_mut(&mut self) -> &mut [u8] {
    self.lease.data_mut()
  }

  /// The slot, as a lease whose data is the bytes. The ring knows nothing of it
  /// any more.
  #[inline]
  pub fn into_lease(self) -> SlabLease {
    self.lease
  }
}

/// Why a receive is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RecvEnd {
  /// Nothing more comes: the peer has closed its side, or [`Ring::shutdown`] has
  /// ended this one. Everything that came before that was received.
  Eof,
  /// The receive was cancelled, its socket was closed, or its direction was ended
  /// with [`Ring::shutdown`].
  Cancelled,
  /// The connection has failed, or the socket cannot receive.
  Failed(OsError),
}

/// Something that has happened to a ring.
///
/// Every event of an operation carries the `token` that the operation was given.
#[derive(Debug)]
#[non_exhaustive]
pub enum Event {
  /// An [`accept`](Ring::accept) is over.
  Accepted {
    /// The number given to the accept.
    token: u64,
    /// The connection, which the ring owns, and its peer's address if that is
    /// one of IPv4 or IPv6. Or why there is no connection.
    ///
    /// An accept that was cancelled can still have brought one.
    result: Result<(Socket, Option<SocketAddr>), OsError>,
  },
  /// A [`recv`](Ring::recv) has brought bytes, and goes on. They follow the ones
  /// that it brought before.
  Received {
    /// The number given to the receive.
    token: u64,
    /// The bytes.
    buf: RxBuf,
  },
  /// A [`recv`](Ring::recv) is over. This is its last event.
  RecvEnded {
    /// The number given to the receive.
    token: u64,
    /// Why it is over.
    why: RecvEnd,
  },
  /// A [`connect`](Ring::connect) is over.
  Connected {
    /// The number given to the connect.
    token: u64,
    /// Whether the connection is there, or why not.
    result: Result<(), OsError>,
  },
  /// A [`send`](Ring::send) is over.
  Sent {
    /// The number given to the send.
    token: u64,
    /// How many bytes the kernel has taken. That is all of them, unless the send
    /// has failed.
    sent: usize,
    /// Why the send has not sent all of its bytes. For one that was cancelled that
    /// is `ECANCELED`.
    failed: Option<OsError>,
    /// The memory, or nothing if it was a received buffer, which was recycled.
    /// That is so also if the send has failed: what was not sent is gone.
    bytes: Option<TxBuf>,
  },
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
  /// The receive buffers that the kernel can have at the moment, of every size
  /// class. They are fewer than the ring was made for while the pool has no slot
  /// left.
  pub lent: u32,
  /// The receives that wait at the moment, because the kernel has no buffer for
  /// them. Nothing is lost: what their peers send stays in the sockets.
  pub waiting: u32,
  /// The receive buffers that are out of use until the ring goes: an error has
  /// named them, and nobody can tell whether the kernel still has them. It hardly
  /// ever happens.
  pub doubtful: u32,
  /// The completions that named nothing in flight. Each was ignored. A kernel
  /// that keeps its word sends none.
  pub strays: u64,
}

/// An io_uring instance for one thread, with its operations and sockets.
///
/// The ring belongs to the thread that creates it, and cannot leave it.
///
/// ```no_run
/// use std::net::TcpListener;
///
/// use memslab::{LocalSlabPool, PoolConfig};
/// use memslab_uring::{Event, Ring, RingConfig, Wait};
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let pool = LocalSlabPool::new(PoolConfig::new())?;
/// let class = pool.class_for(16 * 1024).expect("a class of such slots");
/// let mut ring = Ring::new(&RingConfig::new(1024, 512), &pool)?;
///
/// let listener = TcpListener::bind("127.0.0.1:0")?;
/// let listener = ring.adopt(listener.into())?;
/// ring.accept(listener, 0)?;
/// loop {
///   ring.turn(Wait::forever())?;
///   while let Some(event) = ring.next_event() {
///     match event {
///       Event::Accepted { result, .. } => {
///         let (socket, _peer) = result?;
///         ring.recv(socket, class, 1)?;
///         ring.accept(listener, 0)?;
///       }
///       Event::Received { buf, .. } => {
///         println!("{} bytes", buf.data().len());
///         ring.recycle(buf);
///       }
///       _ => {}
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
  /// `rx` is the pool that the receive buffers come from. Each of its size
  /// classes can be received into, and lends the kernel as many slots as
  /// [`RingConfig::with_rx`] says, or as many as it has. Other things may use the
  /// pool too.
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
    let sizes = config.resolve(rx).map_err(SetupError::Config)?;
    let number = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut driver = Driver::new(Linux, &sizes, rx)?;
    driver.set_ring_number(number);
    Ok(Self {
      driver,
      number,
      _not_send: PhantomData,
    })
  }

  /// Gives a socket a place in the ring. From now on the ring owns its
  /// descriptor.
  ///
  /// The ring is for stream sockets: on a datagram or seqpacket socket an empty
  /// message would count as the end of what [`recv`](Self::recv) receives.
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

  /// Accepts one connection from `listener`. [`Event::Accepted`] brings it.
  ///
  /// A place for the new socket is kept from now on. Several accepts can wait on
  /// one listener, so that the next connection finds one while the ring is busy
  /// with the last.
  ///
  /// # Errors
  ///
  /// [`SubmitError::Full`] if no operation or no place for a socket is free, and
  /// [`SubmitError::UnknownSocket`] if `listener` names no open socket of this
  /// ring.
  #[inline]
  pub fn accept(&mut self, listener: Socket, token: u64) -> Result<OpId, SubmitError> {
    if listener.ring != self.number {
      return Err(SubmitError::UnknownSocket);
    }
    let key = self.driver.accept(listener.key, token)?;
    Ok(OpId {
      ring: self.number,
      key,
    })
  }

  /// Receives whatever `socket` gets, into slots of `class`, a size class of the
  /// receive pool. [`Event::Received`] brings the bytes, each time that there are
  /// some.
  ///
  /// The receive goes on until the connection ends or fails, or until it is
  /// cancelled. Then [`Event::RecvEnded`] says why. If the kernel runs out of
  /// buffers, the receive waits for one, behind the ones that wait already.
  ///
  /// It is for a stream socket: on a datagram or seqpacket socket an empty message
  /// would count as the end.
  ///
  /// **A connection can also end without a word,** and then the receive goes on.
  /// The peer or the network can vanish. And a kernel newer than Linux 6.1 can
  /// keep silent about a reset that it finds together with the last bytes. So a
  /// quiet connection needs a time limit of the caller's own.
  ///
  /// # Errors
  ///
  /// [`SubmitError::RecvInFlight`] if the socket receives already,
  /// [`SubmitError::UnknownClass`] if the pool has no such class,
  /// [`SubmitError::UnknownSocket`] if `socket` names no open socket of this
  /// ring, and [`SubmitError::Full`] if no operation is free.
  #[inline]
  pub fn recv(
    &mut self,
    socket: Socket,
    class: SizeClass,
    token: u64,
  ) -> Result<OpId, SubmitError> {
    if socket.ring != self.number {
      return Err(SubmitError::UnknownSocket);
    }
    // A class index is below eight.
    let key = self.driver.recv(socket.key, class.index() as u8, token)?;
    Ok(OpId {
      ring: self.number,
      key,
    })
  }

  /// Gives the kernel back the slot of `buf`, to receive into it again.
  ///
  /// It makes no system call. The slot goes back to its pool instead if the
  /// kernel has enough of them, if the pool wipes what comes back to it, or if
  /// another ring has received `buf`.
  #[inline]
  pub fn recycle(&mut self, buf: RxBuf) {
    if buf.ring == self.number {
      self.driver.recycle(buf.lease);
    }
  }

  /// Connects `socket` to a peer. [`Event::Connected`] says when the connection is
  /// there.
  ///
  /// The socket is one that the caller has made and [adopted](Self::adopt), and
  /// that is not connected yet. If the connect fails or is cancelled, close the
  /// socket and take a new one. What the old one is still good for, nobody says.
  ///
  /// # Errors
  ///
  /// [`SubmitError::UnknownSocket`] if `socket` names no open socket of this ring,
  /// and [`SubmitError::Full`] if no operation is free.
  #[inline]
  pub fn connect(
    &mut self,
    socket: Socket,
    to: SocketAddr,
    token: u64,
  ) -> Result<OpId, SubmitError> {
    if socket.ring != self.number {
      return Err(SubmitError::UnknownSocket);
    }
    let key = self.driver.connect(socket.key, to, token)?;
    Ok(OpId {
      ring: self.number,
      key,
    })
  }

  /// Sends all of `bytes` on `socket`. [`Event::Sent`] says when the kernel has
  /// taken them, and gives their memory back.
  ///
  /// If the socket takes only some of them, the ring sends the rest by itself. That
  /// a peer has received them is another matter, which only the peer can say.
  ///
  /// A socket has one send at a time, because the kernel could mix two of them. So
  /// a program gathers what comes meanwhile, and sends it together.
  ///
  /// # Errors
  ///
  /// The refusal gives the bytes back. It is [`SubmitError::SendInFlight`] if the
  /// socket sends already, [`SubmitError::UnknownSocket`] if `socket` names no open
  /// socket of this ring, and [`SubmitError::Full`] if no operation is free.
  #[inline]
  pub fn send(
    &mut self,
    socket: Socket,
    bytes: impl Into<TxBuf>,
    token: u64,
  ) -> Result<OpId, Refused<TxBuf>> {
    let bytes = bytes.into();
    if socket.ring != self.number {
      return Err(Refused::new(SubmitError::UnknownSocket, bytes));
    }
    match self.driver.send(socket.key, bytes, token) {
      Ok(key) => Ok(OpId {
        ring: self.number,
        key,
      }),
      Err((error, bytes)) => Err(Refused::new(error, bytes)),
    }
  }

  /// Ends one direction of a connection, or both, with one system call.
  ///
  /// **It takes effect at once,** before a send that the ring still has. That send
  /// fails with what is left of it. To end a connection behind the last bytes, wait
  /// for their [`Event::Sent`].
  ///
  /// [`Shutdown::Read`] and [`Shutdown::Both`] cancel the receive on the socket, as
  /// [`cancel`](Self::cancel) does. Another one hands over what has come, and finds
  /// the end behind it.
  ///
  /// It is for a connection that is there. To give up a connect that is still under
  /// way, close the socket.
  ///
  /// # Errors
  ///
  /// [`ShutdownError::UnknownSocket`] if the handle names no open socket of this
  /// ring, and [`ShutdownError::Refused`] with the answer of the system, such as
  /// that there is no connection.
  #[inline]
  pub fn shutdown(&mut self, socket: Socket, how: Shutdown) -> Result<(), ShutdownError> {
    if socket.ring != self.number {
      return Err(ShutdownError::UnknownSocket);
    }
    self.driver.shutdown(socket.key, how)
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

  /// Lends the kernel free slots of the receive pool, hands it everything that was
  /// asked for, waits as `wait` says, and collects what the kernel has finished.
  /// [`next_event`](Self::next_event) then reads it.
  ///
  /// It makes one system call, and one more for every full queue of
  /// submissions. With [`Wait::now`] it makes none at all if there is nothing to
  /// hand over and nothing to collect, so a program may call it in a loop.
  ///
  /// It can return early, without an event. It does not wait while there are
  /// events that no completion has to bring, such as those of operations that
  /// were cancelled before they began, nor while more receives wait for a buffer
  /// than one turn lets go on.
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
    let ring = self.number;
    Some(match self.driver.next()? {
      Happened::Accepted { token, result } => Event::Accepted {
        token,
        result: match result {
          Ok((key, peer)) => Ok((Socket { ring, key }, peer)),
          Err(errno) => Err(OsError::new(errno)),
        },
      },
      Happened::Received { token, lease } => Event::Received {
        token,
        buf: RxBuf::new(lease, ring),
      },
      Happened::RecvEnded { token, why } => Event::RecvEnded { token, why },
      Happened::Connected { token, result } => Event::Connected {
        token,
        result: result.map_err(OsError::new),
      },
      Happened::Sent {
        token,
        sent,
        failed,
        bytes,
      } => Event::Sent {
        token,
        sent,
        failed: failed.map(OsError::new),
        bytes,
      },
      Happened::Closed { token } => Event::Closed { token },
      Happened::Woken => Event::Woken,
      #[cfg(any(test, memslab_uring_sim))]
      trial => unreachable!("a ring of a program starts no trial: {trial:?}"),
    })
  }

  /// A handle that wakes this ring from any thread.
  #[inline]
  pub fn waker(&self) -> Waker {
    Waker(Arc::clone(self.driver.counter()))
  }

  /// What the ring has counted.
  #[inline]
  pub fn stats(&self) -> RingStats {
    let (lent, doubtful) = self.driver.buffers();
    RingStats {
      in_kernel: self.driver.in_kernel(),
      lent,
      waiting: self.driver.waiting(),
      doubtful,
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
///
/// It holds the ring, so it cannot leave the ring's thread either, and `?` does
/// not turn it into an error that can, such as a `Box<dyn Error + Send + Sync>`.
/// [`into_ring`](Self::into_ring) takes the ring out, to finish it later. Whoever
/// drops this drops the ring, and waits for that up to another second.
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
