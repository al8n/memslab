//! A ring that does whatever a list of bytes says, over a simulated kernel that
//! chooses by them too, and a model that knows what must come of it.
//!
//! The property test and the fuzz target both run it. After each step it holds
//! the ring's own account against the kernel's.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use memslab::{ClassSpec, HeapFallback, LocalSlabPool, PoolConfig, SizeClass};

use super::*;
use crate::{
  config::RingConfig,
  kernel::sim::{Release, Sim, SimFd},
};

/// The slots of the pool that the reads take their memory from.
const SLOTS: u16 = 6;

/// An operation that has not had its last event.
#[derive(Debug)]
struct Expected {
  key: Key,
  work: Work,
  /// The number of its socket in [`Model::sockets`], unless it has none.
  socket: Option<usize>,
  cancelled: bool,
}

#[derive(Debug)]
struct ModelSocket {
  key: Key,
  /// The other end, until it is closed.
  far: Option<SimFd>,
  state: ModelState,
  /// What the other end has sent, and no read has fetched.
  sent: VecDeque<u8>,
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
  counter: Arc<SimFd>,
  /// Whether there was a wake that the ring has not reported.
  woken: bool,
  next_token: u64,
  next_byte: u8,
}

/// Runs a ring through what `bytes` say, and panics if it does anything that the
/// model does not expect.
pub(crate) fn run(bytes: &[u8]) {
  let (head, rest) = bytes.split_at(bytes.len().min(4));
  let head = |index: usize| head.get(index).copied().unwrap_or(0);
  let release = Release::ALL[usize::from(head(0)) % Release::ALL.len()];
  let config = RingConfig::new(u32::from(head(1) % 8) + 1, u32::from(head(2) % 4) + 1)
    .with_rx(1)
    .with_sq(u32::from(head(3) % 4) + 1);
  let sizes = config.resolve(0).unwrap();
  let sim = Sim::new(release);
  sim.rule(|rules| rules.no_early_close = true);
  let ring = Driver::new(sim.clone(), &sizes).unwrap();
  let pool = PoolConfig::new()
    .with_classes(&[ClassSpec::at_least(1, SLOTS)])
    .with_heap_fallback(HeapFallback::Never);
  let pool = LocalSlabPool::new(pool).unwrap();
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
    woken: false,
    next_token: 0,
    next_byte: 0,
  };
  for step in rest.chunks(3) {
    let byte = |index: usize| step.get(index).copied().unwrap_or(0);
    model.sim.choose([byte(2)]);
    model.step(byte(0), usize::from(byte(1)));
    model.check();
  }
  model.end();
}

impl Model {
  fn step(&mut self, action: u8, which: usize) {
    match action % 16 {
      0 => self.adopt(),
      1 => self.start(Work::Nop, which),
      2 | 3 => self.start(poll(false), which),
      4 | 5 => self.start(poll(true), which),
      6 | 7 => self.start(Work::Read, which),
      8 => self.cancel(which),
      9 => self.close(which),
      10 | 11 => self.turn(which),
      12 | 13 => {
        for _ in 0..which % 4 {
          self.next();
        }
      }
      14 => self.far_end(which),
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

  fn adopt(&mut self) {
    let (near, far) = self.sim.stream();
    let used = self
      .sockets
      .iter()
      .filter(|socket| socket.state != ModelState::Closed)
      .count();
    match self.ring.adopt(near) {
      Ok(key) => {
        assert!(used < self.sizes.sockets() as usize, "a place too many");
        self.sockets.push(ModelSocket {
          key,
          far: Some(far),
          state: ModelState::Open,
          sent: VecDeque::new(),
        });
      }
      Err(_) => assert_eq!(used, self.sizes.sockets() as usize, "a place is free"),
    }
  }

  fn start(&mut self, work: Work, which: usize) {
    let socket =
      (work != Work::Nop && !self.sockets.is_empty()).then(|| which % self.sockets.len());
    if work != Work::Nop && socket.is_none() {
      return;
    }
    // Two reads at once could get the bytes in either order.
    let reads = |it: &Expected| it.work == Work::Read && it.socket == socket;
    if work == Work::Read && self.live.values().any(reads) {
      return;
    }
    let lease = match work {
      Work::Read => match self.pool.checkout_slot(self.class) {
        Some(lease) => Some(lease),
        None => return,
      },
      _ => None,
    };
    let token = self.token();
    let key = socket.map(|socket| self.sockets[socket].key);
    let open = socket.is_none_or(|socket| self.sockets[socket].state == ModelState::Open);
    match self.ring.start(work, key, token, lease) {
      Ok(key) => {
        assert!(open, "an operation on a socket that is closed");
        assert!(
          self.live.len() < self.sizes.ops() as usize,
          "a slot too many"
        );
        let expected = Expected {
          key,
          work,
          socket,
          cancelled: false,
        };
        self.live.insert(token, expected);
      }
      Err((error, lease)) => {
        assert_eq!(lease.is_some(), work == Work::Read, "the lease comes back");
        let expected = if open {
          assert_eq!(self.live.len(), self.sizes.ops() as usize, "a slot is free");
          SubmitError::Full
        } else {
          SubmitError::UnknownSocket
        };
        assert_eq!(error, expected);
      }
    }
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
      1 => Wait::now().at_least(30),
      2 => Wait::up_to(Duration::from_millis(1)),
      _ => Wait::up_to(Duration::from_millis(1)).at_least(3),
    };
    match self.ring.turn(wait) {
      Ok(()) | Err(TurnError::Refused(Errno::AGAIN)) => {}
      Err(error) => panic!("{error}"),
    }
  }

  fn far_end(&mut self, which: usize) {
    if self.sockets.is_empty() {
      return;
    }
    let number = which / 2 % self.sockets.len();
    let socket = &mut self.sockets[number];
    if which.is_multiple_of(8) {
      socket.far = None;
    } else if let Some(far) = &socket.far {
      self.next_byte = self.next_byte.wrapping_add(1);
      self.sim.send(far, &[self.next_byte]);
      socket.sent.push_back(self.next_byte);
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
        let expected = self.live.remove(&token).expect("a last event for each");
        assert_eq!(expected.key, op);
        assert_eq!(lease.is_some(), expected.work == Work::Read);
        self.dead.push(op);
        match result {
          Err(errno) => {
            assert_eq!(errno, Errno::CANCELED);
            assert!(expected.cancelled, "nobody has cancelled it");
          }
          Ok(result) => match expected.work {
            Work::Nop => assert_eq!(result, 0),
            Work::Poll { .. } => assert_ne!(result, 0),
            Work::Read => {
              let socket = &mut self.sockets[expected.socket.unwrap()];
              let sent: Vec<u8> = socket.sent.drain(..result as usize).collect();
              assert_eq!(lease.unwrap().data(), sent);
              let ended = socket.far.is_none() && socket.sent.is_empty();
              assert!(result > 0 || ended, "an end that nobody has made");
            }
          },
        }
      }
      Happened::Closed { token } => {
        let closed = ModelState::Closing(token);
        let number = self.sockets.iter().position(|it| it.state == closed);
        let number = number.expect("a close for each");
        let left = self.live.values().any(|it| it.socket == Some(number));
        assert!(!left, "an operation outlives its socket");
        let socket = &mut self.sockets[number];
        socket.state = ModelState::Closed;
        if let Some(far) = &socket.far {
          assert!(self.sim.at_end(far), "the descriptor is still open");
        }
      }
      Happened::Woken => {
        assert!(self.woken, "nobody has woken it");
        self.woken = false;
      }
    }
    true
  }

  /// Holds the ring's account of what is in flight against the kernel's.
  fn check(&mut self) {
    assert_eq!(self.ring.strays(), 0, "a completion for nobody");
    let unread = self.ring.instance.completions().numbers();
    let mut numbers = self.sim.numbers();
    numbers.extend(&unread);
    let slots: BTreeSet<u32> = numbers.iter().map(|&it| Key::unpack(it).index).collect();
    assert_eq!(
      slots.len(),
      numbers.len(),
      "two entries for one slot: {numbers:?}"
    );
    assert_eq!(numbers.len(), self.ring.in_kernel() as usize);
    assert!(unread.len() <= self.sizes.waiting() as usize);
    assert_eq!(self.ring.instance.completions().lost(), 0);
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
      assert!(round < 1000, "it never ends: {:?}", self.live);
      while self.next() {}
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
    self.check();
    // Each choice that is left can be another refusal, which costs a slice of
    // the simulated time.
    let left = self.ring.finish(Duration::from_secs(60));
    assert_eq!(left, 0, "the kernel still has an entry");
    let free = self.pool.stats(self.class).unwrap().free();
    assert_eq!(free, SLOTS, "a lease is left");
    drop(self.ring);
    drop(self.sockets);
    drop(self.counter);
    assert_eq!((self.sim.open(), self.sim.has_instance()), (0, false));
    assert_eq!(self.sim.finish_orphans(), 0);
  }
}

fn poll(standing: bool) -> Work {
  Work::Poll {
    events: PollFlags::IN,
    standing,
  }
}
