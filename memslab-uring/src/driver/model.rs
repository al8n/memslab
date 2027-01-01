//! A ring that does whatever a list of bytes says, over a simulated kernel that
//! chooses by them too, and a model that knows what must come of it.
//!
//! The property test and the fuzz target both run it. After each step it holds
//! the ring's own accounts against the kernel's. Before the end, everything that
//! was sent to a receive has to arrive, and the end of what the peer has closed,
//! and every send has to end once the peers read, in waits without a time limit:
//! the simulated kernel panics in one that nothing would end.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use memslab::{ClassSpec, HeapFallback, PoolConfig, SharedLease, SizeClass};

use super::*;
use crate::{
  config::RingConfig,
  kernel::sim::{Release, Sim, SimFd},
  list::NONE,
  ring::RxBuf,
};

/// The slots of the pool, which the receives, the reads and some sends have
/// together.
const SLOTS: u16 = 6;

/// An operation that has not had its last event.
#[derive(Debug)]
struct Expected {
  key: Key,
  work: Work,
  /// The number of its socket in [`Model::sockets`], unless it has none.
  socket: Option<usize>,
  /// Where the bytes start that it sends, if they lie in a slot of the pool.
  sends: Option<usize>,
  cancelled: bool,
}

#[derive(Debug)]
struct ModelSocket {
  key: Key,
  state: ModelState,
  end: End,
}

/// What is on the other side of a socket.
#[derive(Debug)]
enum End {
  Stream {
    /// The other end, until it is closed.
    far: Option<SimFd>,
    tcp: bool,
    /// Whether the other end was closed before it had read everything.
    reset: bool,
    /// Whether the ring has ended the direction in which it receives.
    shut: bool,
    /// What it has sent, and nobody has received.
    sent: VecDeque<u8>,
    /// What the ring has said that it has sent, and what the other end has read, as
    /// far as only one of the two is known.
    said: VecDeque<u8>,
    read: VecDeque<u8>,
  },
  /// The peers that wait to be accepted, by their ports.
  Listener(BTreeMap<u16, SimFd>),
  /// Nothing yet, or a listener that it was to connect to. It gets one such chance.
  Nobody(Option<SimFd>),
}

impl End {
  fn stream(sim: &Sim, far: SimFd) -> Self {
    Self::Stream {
      tcp: sim.is_tcp(&far),
      far: Some(far),
      reset: false,
      shut: false,
      sent: VecDeque::new(),
      said: VecDeque::new(),
      read: VecDeque::new(),
    }
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelState {
  Open,
  Closing(u64),
  Closed,
}

struct Model {
  sim: Sim,
  ring: Driver<Sim>,
  sizes: ResolvedRing,
  pool: LocalSlabPool,
  class: SizeClass,
  live: BTreeMap<u64, Expected>,
  dead: Vec<Key>,
  sockets: Vec<ModelSocket>,
  /// The buffers that were received, and not given back.
  held: VecDeque<SlabLease>,
  /// What several sends can share, while there are to be more of them.
  shared: VecDeque<SharedLease>,
  counter: Arc<SimFd>,
  /// Whether there was a wake that the ring has not reported.
  woken: bool,
  next_token: u64,
  next_byte: u8,
  next_port: u16,
}

/// Actions that a script can ask for. Each goes with a number, which says to what it
/// is done, or how.
pub(crate) mod act {
  /// The ring gets a stream: TCP, or of Unix sockets if the number is odd.
  pub(crate) const STREAM: u8 = 0;
  /// Waits until a socket can be read, once.
  pub(crate) const POLL: u8 = 3;
  /// The same, again and again.
  pub(crate) const STANDING_POLL: u8 = 4;
  pub(crate) const RECEIVE: u8 = 6;
  /// Cancels an operation that is not over.
  pub(crate) const CANCEL: u8 = 10;
  pub(crate) const CLOSE: u8 = 11;
  /// A turn. With the number 0 it does not wait.
  pub(crate) const TURN: u8 = 12;
  /// Reads so many events.
  pub(crate) const EVENTS: u8 = 15;
  /// The far end of a stream closes with the number 0, and sends a byte with 1.
  pub(crate) const FAR_END: u8 = 18;
  /// Sends. With the number 8 that is more than a socket holds.
  pub(crate) const SEND: u8 = 23;
}

/// Runs a script on the newest release, with a ring for four operations, four sockets
/// and one receive buffer. A step is an action, the number that goes with it, and the
/// kernel's next choice.
#[cfg(test)]
pub(crate) fn run_script(steps: &[[u8; 3]]) {
  const HEAD: &[u8] = &[3; 4];
  run(&[HEAD, steps.as_flattened()].concat());
}

/// Runs a ring through what `bytes` say, and panics if it does anything that the
/// model does not expect.
pub(crate) fn run(bytes: &[u8]) {
  let (head, rest) = bytes.split_at(bytes.len().min(4));
  let head = |index: usize| head.get(index).copied().unwrap_or(0);
  let release = Release::ALL[usize::from(head(0)) % Release::ALL.len()];
  let config = RingConfig::new(u32::from(head(1) % 8) + 1, u32::from(head(2) % 4) + 1)
    .with_rx(1 << (head(2) / 4 % 3))
    .with_sq(u32::from(head(3) % 4) + 1);
  let sizes = config.resolve_for(1).unwrap();
  let sim = Sim::new(release);
  sim.rule(|rules| {
    rules.no_early_close = true;
    rules.no_room_for_more = head(3) / 4 % 4 == 1;
  });
  let pool = PoolConfig::new()
    .with_classes(&[ClassSpec::at_least(1, SLOTS)])
    .with_heap_fallback(HeapFallback::Never);
  let pool = LocalSlabPool::new(pool).unwrap();
  let ring = Driver::new(sim.clone(), &sizes, &pool).unwrap();
  let (class, _) = pool.classes().next().unwrap();
  let mut model = Model {
    counter: Arc::clone(ring.counter()),
    sim,
    ring,
    sizes,
    pool,
    class,
    live: BTreeMap::new(),
    dead: Vec::new(),
    sockets: Vec::new(),
    held: VecDeque::new(),
    shared: VecDeque::new(),
    woken: false,
    next_token: 0,
    next_byte: 0,
    next_port: 0,
  };
  for step in rest.chunks(3) {
    let byte = |index: usize| step.get(index).copied().unwrap_or(0);
    model.sim.choose([byte(2)]);
    model.step(byte(0), usize::from(byte(1)));
    model.check();
  }
  model.drain();
  model.end();
}

impl Model {
  fn step(&mut self, action: u8, which: usize) {
    match action % 32 {
      act::STREAM => {
        let (near, far) = if which.is_multiple_of(2) {
          self.sim.connection()
        } else {
          self.sim.pair()
        };
        let end = End::stream(&self.sim, far);
        self.adopt(near, end);
      }
      1 => {
        let listener = self.sim.listener(which.is_multiple_of(2));
        self.adopt(listener, End::Listener(BTreeMap::new()));
      }
      2 => self.start(Work::Nop, which),
      act::POLL => self.start(poll(false), which),
      act::STANDING_POLL => self.start(poll(true), which),
      5 => self.start(Work::Read, which),
      act::RECEIVE..=8 => self.start(Work::Recv { group: 0 }, which),
      9 => self.start(ACCEPT, which),
      act::CANCEL => self.cancel(which),
      act::CLOSE => self.close(which),
      act::TURN..=14 => self.turn(which),
      act::EVENTS..=17 => {
        for _ in 0..which % 4 {
          self.next();
        }
      }
      act::FAR_END..=19 => self.far_end(which),
      20 | 21 => {
        if let Some(lease) = self.held.pop_front() {
          self.ring.recycle(lease);
        }
      }
      22 => drop(self.held.pop_back()),
      act::SEND..=25 => self.start(Work::Send, which),
      26 | 27 => self.far_reads(which),
      28 => self.adopt(self.sim.socket(), End::Nobody(None)),
      29 => self.start(Work::Connect, which),
      30 => self.shutdown(which),
      _ => {
        self.sim.signal(&self.counter);
        self.woken = true;
      }
    }
  }

  fn token(&mut self) -> u64 {
    self.next_token += 1;
    self.next_token
  }

  /// How many places of the socket table are taken: by sockets, and by accepts
  /// that keep one for a connection.
  fn places(&self) -> usize {
    let sockets = self.sockets.iter();
    let sockets = sockets.filter(|socket| socket.state != ModelState::Closed);
    let accepts = self.live.values().filter(|it| it.work == ACCEPT);
    sockets.count() + accepts.count()
  }

  fn adopt(&mut self, fd: SimFd, end: End) {
    let room = self.places() < self.sizes.sockets() as usize;
    match self.ring.adopt(fd) {
      Ok(key) => {
        assert!(room, "a place too many");
        self.sockets.push(ModelSocket {
          key,
          state: ModelState::Open,
          end,
        });
      }
      Err(_) => assert!(!room, "a place is free"),
    }
  }

  /// The operations of a socket that do `work`, whatever else that says.
  fn has(&self, socket: usize, work: Work) -> bool {
    self
      .live
      .values()
      .any(|it| it.work == work && it.socket == Some(socket))
  }

  fn start(&mut self, work: Work, which: usize) {
    let socket =
      (work != Work::Nop && !self.sockets.is_empty()).then(|| which % self.sockets.len());
    let receives = Work::Recv { group: 0 };
    if let Some(socket) = socket {
      // Two that read at once could get the bytes in either order.
      let reads = work == Work::Read || work == receives;
      if reads && self.has(socket, Work::Read) || work == Work::Read && self.has(socket, receives) {
        return;
      }
      let fits = match self.sockets[socket].end {
        End::Listener(_) => work == ACCEPT,
        End::Nobody(ref listener) => work == Work::Connect && listener.is_none(),
        End::Stream { .. } => work != ACCEPT && work != Work::Connect,
      };
      if !fits {
        return;
      }
    } else if work != Work::Nop {
      return;
    }

    let key = socket.map(|socket| self.sockets[socket].key);
    let token = self.token();
    let open = socket.is_none_or(|socket| self.sockets[socket].state == ModelState::Open);
    let mut room = self.live.len() < self.sizes.ops() as usize;
    let mut expected = SubmitError::Full;
    let mut sends = None;
    let answer = match (work, key) {
      (Work::Recv { group }, Some(key)) => {
        if open && self.has(socket.unwrap(), work) {
          (room, expected) = (false, SubmitError::RecvInFlight);
        }
        self.ring.recv(key, group, token)
      }
      (Work::Accept { .. }, Some(key)) => {
        room &= self.places() < self.sizes.sockets() as usize;
        self.ring.accept(key, token)
      }
      (Work::Connect, Some(key)) => {
        let listener = self.sim.listener(true);
        let to = self.sim.address(&listener);
        let answer = self.ring.connect(key, to, token);
        if answer.is_ok() {
          self.sockets[socket.unwrap()].end = End::Nobody(Some(listener));
        }
        answer
      }
      (Work::Send, Some(key)) => {
        if open && self.has(socket.unwrap(), work) {
          (room, expected) = (false, SubmitError::SendInFlight);
        }
        let bytes = self.something_to_send(which);
        let len = bytes.data().len();
        let in_a_slot = matches!(bytes, TxBuf::Received(_) | TxBuf::Shared(_));
        sends = in_a_slot.then(|| bytes.data().as_ptr().addr());
        self.ring.send(key, bytes, token).map_err(|(error, bytes)| {
          assert_eq!(bytes.data().len(), len, "the bytes come back");
          self.give_back(bytes);
          error
        })
      }
      _ => {
        let lease = match work {
          Work::Read => match self.pool.checkout_slot(self.class) {
            Some(lease) => Some(lease),
            None => return,
          },
          _ => None,
        };
        self
          .ring
          .start(work, key, token, lease)
          .map_err(|(error, lease)| {
            assert_eq!(lease.is_some(), work == Work::Read, "the lease comes back");
            error
          })
      }
    };
    match answer {
      Ok(key) => {
        assert!(open, "an operation on a socket that is closed");
        assert!(room, "an operation too many");
        let expected = Expected {
          key,
          work,
          socket,
          sends,
          cancelled: false,
        };
        self.live.insert(token, expected);
      }
      Err(error) if open => {
        assert!(!room, "there is room for it");
        assert_eq!(error, expected);
      }
      Err(error) => assert_eq!(error, SubmitError::UnknownSocket),
    }
  }

  /// A buffer that has come in, if there is one, or something that other sends share,
  /// or new bytes: now and then more than a socket holds.
  fn something_to_send(&mut self, which: usize) -> TxBuf {
    let (kind, which) = (which % 4, which / 4);
    if kind == 1
      && let Some(lease) = self.held.pop_front()
    {
      return TxBuf::Received(RxBuf::new(lease, 0));
    }
    if kind == 2
      && let Some(reader) = self.something_shared(which)
    {
      return reader.into();
    }
    let len = [3, 0, 7000, 500][which % 4];
    self.new_bytes(len).into()
  }

  /// One more reader of what others send too, or the first one of something new, if
  /// the pool has a slot for that.
  fn something_shared(&mut self, which: usize) -> Option<SharedLease> {
    if which.is_multiple_of(4) || self.shared.is_empty() {
      let mut lease = self.pool.checkout_slot(self.class)?;
      lease.extend_from_slice(&self.new_bytes(500)).unwrap();
      self.shared.push_back(lease.into_shared().unwrap());
      if self.shared.len() > 2 {
        self.shared.pop_front();
      }
      return self.shared.back().cloned();
    }
    Some(self.shared[which / 4 % self.shared.len()].clone())
  }

  fn new_bytes(&mut self, len: usize) -> Vec<u8> {
    let next = || {
      self.next_byte = self.next_byte.wrapping_add(1);
      self.next_byte
    };
    core::iter::repeat_with(next).take(len).collect()
  }

  /// What was to be sent comes back. A buffer that has come in goes to the kernel,
  /// and the pool gets a slot that nobody else reads.
  fn give_back(&mut self, bytes: TxBuf) {
    if let TxBuf::Received(buf) = bytes {
      self.ring.recycle(buf.into_lease());
    }
  }

  /// The other end of a socket reads some of what has come, or all.
  fn far_reads(&mut self, which: usize) {
    if self.sockets.is_empty() {
      return;
    }
    let number = which / 2 % self.sockets.len();
    let most = if which.is_multiple_of(2) {
      100
    } else {
      usize::MAX
    };
    self.read_from(number, most);
  }

  /// Reads at the other end of a socket, and holds that against what the ring says.
  fn read_from(&mut self, number: usize, most: usize) {
    if let End::Stream {
      far: Some(far),
      said,
      read,
      ..
    } = &mut self.sockets[number].end
    {
      read.extend(self.sim.read(far, most));
      let both = said.len().min(read.len());
      assert!(said.drain(..both).eq(read.drain(..both)), "other bytes");
    }
  }

  /// Ends one direction of a socket, or both. With the one in which it receives, its
  /// receive is cancelled.
  fn shutdown(&mut self, which: usize) {
    if self.sockets.is_empty() {
      return;
    }
    let number = which % self.sockets.len();
    let directions = [Shutdown::Write, Shutdown::Read, Shutdown::Both];
    let how = directions[which / self.sockets.len() % 3];
    let hears_nothing = how != Shutdown::Write;
    let socket = &mut self.sockets[number];
    let expected = match (socket.state, &mut socket.end) {
      (ModelState::Open, End::Stream { shut, .. }) => {
        *shut |= hears_nothing;
        for expected in self.live.values_mut() {
          let receives = expected.work == Work::Recv { group: 0 };
          expected.cancelled |= hears_nothing && receives && expected.socket == Some(number);
        }
        Ok(())
      }
      (ModelState::Open, End::Nobody(None)) => {
        let errno = OsError::new(Errno::NOTCONN);
        Err(ShutdownError::Refused(errno))
      }
      (ModelState::Open, End::Nobody(Some(_)) | End::Listener(_)) => return,
      _ => Err(ShutdownError::UnknownSocket),
    };
    assert_eq!(self.ring.shutdown(socket.key, how), expected);
  }

  fn cancel(&mut self, which: usize) {
    if which % 4 == 3 && !self.dead.is_empty() {
      let dead = self.dead[which % self.dead.len()];
      assert!(!self.ring.cancel(dead), "an operation that is over");
    } else if !self.live.is_empty() {
      let position = which % self.live.len();
      let expected = self.live.values_mut().nth(position).unwrap();
      expected.cancelled = true;
      assert!(self.ring.cancel(expected.key), "an operation that goes on");
    }
  }

  fn close(&mut self, which: usize) {
    if self.sockets.is_empty() {
      return;
    }
    let token = self.token();
    let number = which % self.sockets.len();
    let socket = &mut self.sockets[number];
    let open = socket.state == ModelState::Open;
    assert_eq!(self.ring.close(socket.key, token), open);
    if open {
      socket.state = ModelState::Closing(token);
      for expected in self.live.values_mut() {
        expected.cancelled |= expected.socket == Some(number);
      }
    }
  }

  fn turn(&mut self, which: usize) {
    let wait = match which % 4 {
      0 => Wait::now(),
      1 => Wait::batch(30, Duration::ZERO),
      2 => Wait::up_to(Duration::from_millis(1)),
      _ => Wait::batch(3, Duration::from_millis(1)),
    };
    self.turn_with(wait);
  }

  fn turn_with(&mut self, wait: Wait) {
    match self.ring.turn(wait) {
      Ok(()) | Err(TurnError::Refused(NO_MEMORY)) => {}
      Err(error) => panic!("{error}"),
    }
  }

  /// The other side of a socket goes away, sends something, or connects.
  fn far_end(&mut self, which: usize) {
    if self.sockets.is_empty() {
      return;
    }
    let number = which / 2 % self.sockets.len();
    let socket = &mut self.sockets[number];
    let open = socket.state == ModelState::Open;
    match &mut socket.end {
      End::Stream { far, reset, .. } if which.is_multiple_of(8) => {
        if let Some(far) = far.take() {
          *reset = self.sim.unread(&far) > 0;
        }
      }
      // Behind an end that the ring has set, a Unix socket's peer cannot send, and
      // what TCP brings may come before a receive has told of that end or after it.
      End::Stream { shut: true, .. } => {}
      End::Stream { far, sent, .. } => {
        // Now and then more than one buffer holds.
        let len = if which % 64 == 7 { 5000 } else { 1 };
        if let Some(far) = far {
          let next = || {
            self.next_byte = self.next_byte.wrapping_add(1);
            self.next_byte
          };
          let bytes: Vec<u8> = core::iter::repeat_with(next).take(len).collect();
          self.sim.send(far, &bytes);
          sent.extend(bytes);
        }
      }
      End::Nobody(_) => {}
      End::Listener(peers) if open => {
        self.next_port += 1;
        let port = self.next_port.to_be_bytes();
        let family = 2_u16.to_ne_bytes();
        let mut address = [&family[..], &port, &[192, 0, 2, 1]].concat();
        address.resize(16, 0);
        let listener = self.ring.descriptor(socket.key).expect("an open listener");
        peers.insert(self.next_port, self.sim.connect(listener, &address));
      }
      End::Listener(_) => {}
    }
  }

  /// Reads one event, and holds it against what was asked for.
  fn next(&mut self) -> bool {
    let Some(happened) = self.ring.next() else {
      return false;
    };
    match happened {
      Happened::Went { op, token, result } => {
        let expected = &self.live[&token];
        assert_eq!(expected.key, op);
        assert!(!expected.cancelled, "a cancelled operation goes on");
        assert_eq!(expected.work, poll(true));
        assert_ne!(result, 0);
      }
      Happened::Ended {
        op,
        token,
        result,
        lease,
      } => {
        let expected = self.over(token);
        assert_eq!(expected.key, op);
        assert_eq!(lease.is_some(), expected.work == Work::Read);
        match result {
          Err(Errno::CONNRESET) => assert!(self.was_reset(expected.socket.unwrap())),
          Err(errno) => {
            assert_eq!(errno, Errno::CANCELED);
            assert!(expected.cancelled, "nobody has cancelled it");
          }
          Ok(result) => match expected.work {
            Work::Nop => assert_eq!(result, 0),
            Work::Read => {
              let lease = lease.unwrap();
              assert_eq!(lease.data().len(), result as usize);
              self.received(expected.socket.unwrap(), lease.data());
              assert!(result > 0 || self.ended(expected.socket.unwrap()));
            }
            _ => assert_ne!(result, 0),
          },
        }
      }
      Happened::Received { token, lease } => {
        let expected = &self.live[&token];
        assert_eq!(expected.work, Work::Recv { group: 0 });
        assert!(!lease.data().is_empty(), "bytes that are none");
        let socket = expected.socket.unwrap();
        self.received(socket, lease.data());
        self.held.push_back(lease);
      }
      Happened::RecvEnded { token, why } => {
        let expected = self.over(token);
        assert_eq!(expected.work, Work::Recv { group: 0 });
        match why {
          RecvEnd::Eof => assert!(self.ended(expected.socket.unwrap())),
          RecvEnd::Cancelled => assert!(expected.cancelled, "nobody has cancelled it"),
          // The simulated kernel has ended it so often.
          RecvEnd::Failed(error) => {
            let own = [Errno::CANCELED, Errno::INTR].map(OsError::new);
            let reset = error == OsError::new(Errno::CONNRESET);
            let was_reset = reset && self.was_reset(expected.socket.unwrap());
            assert!(own.contains(&error) || was_reset, "{error}");
          }
        }
      }
      Happened::Accepted { token, result } => {
        let expected = self.over(token);
        assert_eq!(expected.work, ACCEPT);
        match result {
          Ok((key, from)) => {
            let listener = &mut self.sockets[expected.socket.unwrap()];
            let End::Listener(peers) = &mut listener.end else {
              panic!("a connection from a stream");
            };
            let port = from.expect("every peer has an address").port();
            let far = peers.remove(&port).expect("a peer that has connected");
            self.sockets.push(ModelSocket {
              key,
              state: ModelState::Open,
              end: End::stream(&self.sim, far),
            });
          }
          Err(errno) => {
            assert_eq!(errno, Errno::CANCELED);
            assert!(expected.cancelled, "nobody has cancelled it");
          }
        }
      }
      Happened::Connected { token, result } => {
        let expected = self.over(token);
        assert_eq!(expected.work, Work::Connect);
        match result {
          Ok(()) => {
            let end = &mut self.sockets[expected.socket.unwrap()].end;
            let End::Nobody(Some(listener)) = end else {
              panic!("nobody was there to connect to");
            };
            let far = self.sim.accept(listener);
            *end = End::stream(&self.sim, far);
          }
          Err(errno) => {
            assert_eq!(errno, Errno::CANCELED);
            assert!(expected.cancelled, "nobody has cancelled it");
          }
        }
      }
      Happened::Sent {
        token,
        sent,
        failed,
        bytes,
      } => {
        let expected = self.over(token);
        assert_eq!(expected.work, Work::Send);
        let len = bytes.data().len();
        assert!(sent == len && (failed.is_none() || len == 0) || sent < len && failed.is_some());
        let socket = expected.socket.unwrap();
        if let End::Stream { said, .. } = &mut self.sockets[socket].end {
          said.extend(&bytes.data()[..sent]);
        }
        self.read_from(socket, 0);
        match failed {
          Some(Errno::CANCELED) => assert!(expected.cancelled, "nobody has cancelled it"),
          // The simulated kernel has ended it so often, or the connection is gone.
          Some(errno) => assert!(matches!(
            errno,
            Errno::INTR | Errno::NOMEM | Errno::PIPE | Errno::CONNRESET
          )),
          None => {}
        }
        self.give_back(bytes);
      }
      Happened::Closed { token } => {
        let closed = ModelState::Closing(token);
        let number = self.sockets.iter().position(|it| it.state == closed);
        let number = number.expect("a close for each");
        let left = self.live.values().any(|it| it.socket == Some(number));
        assert!(!left, "an operation outlives its socket");
        let socket = &mut self.sockets[number];
        socket.state = ModelState::Closed;
        let ends: Vec<&SimFd> = match &socket.end {
          End::Stream { far, .. } => far.iter().collect(),
          End::Listener(peers) => peers.values().collect(),
          End::Nobody(_) => Vec::new(),
        };
        for end in ends {
          assert!(self.sim.is_alone(end), "the descriptor is still open");
        }
      }
      Happened::Woken => {
        assert!(self.woken, "nobody has woken it");
        self.woken = false;
      }
    }
    true
  }

  /// An operation has had its last event.
  fn over(&mut self, token: u64) -> Expected {
    let expected = self.live.remove(&token).expect("a last event for each");
    self.dead.push(expected.key);
    expected
  }

  /// Bytes have come from a socket: the next ones that were sent.
  fn received(&mut self, socket: usize, bytes: &[u8]) {
    let End::Stream { sent, .. } = &mut self.sockets[socket].end else {
      panic!("bytes from a listener");
    };
    assert!(bytes.len() <= sent.len(), "more bytes than were sent");
    let expected: Vec<u8> = sent.drain(..bytes.len()).collect();
    assert_eq!(bytes, expected);
  }

  /// Whether a socket has nothing more to give.
  fn ended(&self, socket: usize) -> bool {
    match &self.sockets[socket].end {
      End::Stream {
        far, shut, sent, ..
      } => (far.is_none() || *shut) && sent.is_empty(),
      _ => false,
    }
  }

  /// Whether the peer has closed its end before it had read everything.
  fn was_reset(&self, socket: usize) -> bool {
    matches!(self.sockets[socket].end, End::Stream { reset: true, .. })
  }

  /// Holds the ring's accounts of what the kernel has against the kernel's.
  fn check(&mut self) {
    assert_eq!(self.ring.strays(), 0, "a completion for nobody");
    assert_eq!(
      self.ring.groups.needs_fill(),
      self.ring.groups.expected_needs_fill(),
      "needs_fill mask disagrees with group free lists"
    );
    assert_eq!(
      self.ring.ops.waiting_mask(),
      self.ring.ops.expected_waiting_mask(),
      "waiting_mask disagrees with waiting receive lists"
    );
    let unread = self.ring.instance.completions().unread();
    assert!(unread.len() <= self.sizes.waiting() as usize);
    assert_eq!(self.ring.instance.completions().lost(), 0);

    let mut numbers = self.sim.numbers();
    let last = unread.iter().filter(|completion| completion.is_last());
    numbers.extend(last.map(Completion::user_data));
    let slots: BTreeSet<u32> = numbers.iter().map(|&it| Key::unpack(it).index()).collect();
    assert_eq!(
      slots.len(),
      numbers.len(),
      "two entries for one slot: {numbers:?}"
    );
    assert_eq!(numbers.len(), self.ring.in_kernel() as usize);

    // Each buffer is in one place: with the kernel, in a completion, with whoever
    // has received it, or in the pool.
    let kernel = self.sim.lent(0);
    let named = unread
      .iter()
      .filter(|completion| completion.outcome().is_ok());
    let named: Vec<u16> = named.filter_map(Completion::buffer).collect();
    let numbers: BTreeSet<u16> = kernel.iter().map(|buffer| buffer.number).collect();
    let numbers = numbers.union(&named.iter().copied().collect()).count();
    let held = self.held.iter().map(|lease| lease.as_ptr().addr());
    let places: BTreeSet<usize> = kernel.iter().map(|it| it.at.addr()).chain(held).collect();
    let once = numbers == kernel.len() + named.len();
    assert!(
      once && places.len() == kernel.len() + self.held.len(),
      "a buffer is lent twice: {kernel:?}, and {named:?} in completions"
    );
    let (lent, doubtful) = self.ring.buffers();
    let reads = self.live.values().filter(|it| it.work == Work::Read);
    // However many send the bytes of a slot, it is one slot.
    let shared = self.shared.iter().map(|it| it.data().as_ptr().addr());
    let sent = self.live.values().filter_map(|it| it.sends);
    let sent: BTreeSet<usize> = sent.chain(shared).collect();
    let taken = self.held.len() + reads.count() + sent.len() + (lent + doubtful) as usize;
    assert_eq!(taken + self.free(), usize::from(SLOTS), "a slot is missing");
  }

  fn free(&self) -> usize {
    usize::from(self.pool.stats(self.class).unwrap().free())
  }

  /// Everything that was sent to a receive arrives, and the end behind it, once
  /// there are buffers. Everything that the ring sends goes out, once the peers
  /// read.
  fn drain(&mut self) {
    self.held.clear();
    self.shared.clear();
    for expected in self.live.values_mut() {
      if expected.work == Work::Read {
        expected.cancelled = true;
        assert!(self.ring.cancel(expected.key));
      }
    }
    for round in 0.. {
      assert!(
        round < 1000,
        "it never comes, or a cancelled operation goes on: {:?}",
        self.live
      );
      while self.next() {}
      self.held.clear();
      for number in 0..self.sockets.len() {
        self.read_from(number, usize::MAX);
      }
      let sends = self.live.values().any(|it| it.work == Work::Send);
      let receives = Work::Recv { group: 0 };
      let mut receives = self
        .live
        .values()
        .filter(|it| it.work == receives && !it.cancelled);
      let comes = |it: &Expected| match &self.sockets[it.socket.unwrap()].end {
        End::Stream { shut: true, .. } => true,
        // The kernel can keep silent about a reset.
        End::Stream {
          far: None,
          tcp: true,
          reset: true,
          sent,
          ..
        } => !sent.is_empty(),
        End::Stream { far, sent, .. } => far.is_none() || !sent.is_empty(),
        _ => false,
      };
      let missing = receives.any(comes);
      if sends {
        self.turn_with(Wait::forever());
        self.check();
        continue;
      }
      for socket in &self.sockets {
        if let End::Stream {
          far: Some(_),
          said,
          read,
          ..
        } = &socket.end
        {
          assert!(said.is_empty() && read.is_empty(), "not all has arrived");
        }
      }
      // Errors can put every slot out of use, or every number. Then no buffer
      // comes any more.
      let (lent, doubtful) = self.ring.buffers();
      let spent = self.free() == 0 || doubtful == self.sizes.rx();
      if !missing || lent == 0 && spent {
        return;
      }
      self.turn_with(Wait::forever());
      self.check();
    }
  }

  /// Closes everything, and expects that all of it ends without another push
  /// from outside.
  fn end(mut self) {
    for number in 0..self.sockets.len() {
      self.close(number);
    }
    for expected in self.live.values_mut() {
      expected.cancelled = true;
      assert!(self.ring.cancel(expected.key));
    }
    for round in 0.. {
      // All operations are cancelled by now, and all sockets are closing.
      assert!(
        round < 1000,
        "a cancelled operation goes on, or a close: {:?}",
        self.live
      );
      while self.next() {}
      // A connection can have come after its accept was cancelled.
      for number in 0..self.sockets.len() {
        if self.sockets[number].state == ModelState::Open {
          self.close(number);
        }
      }
      let open = self
        .sockets
        .iter()
        .any(|socket| socket.state != ModelState::Closed);
      if self.live.is_empty() && !open && !self.woken {
        break;
      }
      self.turn(2);
      self.check();
    }
    self.held.clear();
    self.check();
    // Each choice that is left can be another refusal, which costs a slice of
    // the simulated time.
    let left = self.ring.finish(Duration::from_secs(60));
    assert_eq!(left, 0, "the kernel still has an entry");
    drop(self.ring);
    let free = self.pool.stats(self.class).unwrap().free();
    assert_eq!(free, SLOTS, "a lease is left");
    drop(self.sockets);
    drop(self.counter);
    assert_eq!((self.sim.open(), self.sim.has_instance()), (0, false));
    assert_eq!(self.sim.finish_orphans(), 0);
  }
}

/// An accept. The model does not know which place the ring keeps for it.
const ACCEPT: Work = Work::Accept { place: NONE };

fn poll(standing: bool) -> Work {
  Work::Poll {
    events: PollFlags::IN,
    standing,
  }
}
