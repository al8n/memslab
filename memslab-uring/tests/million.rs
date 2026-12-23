//! A server and its clients exchange a million messages over TCP, each side with a
//! ring and a thread of its own. After its start neither thread allocates anything,
//! although connections come and go the whole time, and both sides have less of
//! everything than they could use: of operations, of sockets, and of buffers.
//!
//! The server sends back whatever comes in, in the buffers in which it came. The
//! clients look at every byte of it. Now and then they keep a buffer, and look
//! whether anybody writes to it when it is theirs.

#![cfg(target_os = "linux")]

use std::{
  collections::VecDeque,
  net::{Shutdown, SocketAddr, TcpListener},
  sync::mpsc,
  thread,
  time::{Duration, Instant},
};

use memslab::{ClassSpec, HeapFallback, LocalSlabPool, PoolConfig, SizeClass, SlabLease};
use memslab_seal::{OnAllocation, Sealable, seal};
use memslab_uring::{
  Event, RecvEnd, Ring, RingConfig, RxBuf, Socket, SubmitError, TxBuf, Wait, Waker,
};
use rustix::net::{AddressFamily, SocketFlags, SocketType, socket_with, sockopt::set_tcp_nodelay};

#[global_allocator]
static ALLOCATOR: Sealable = Sealable::system();

/// A build for debugging takes a hundred times as long for each.
const MESSAGES: u64 = if cfg!(debug_assertions) {
  30_000
} else {
  1_000_000
};

/// The connections that there are at once.
const CONNECTIONS: usize = 32;

/// The receive buffers of each side. A message can take five of them.
const BUFFERS: u16 = 24;

/// How many of them the clients keep.
const KEPT: usize = 4;

/// The most that one message holds.
const LONGEST: usize = 16 << 10;

/// Longer than anything here takes, unless something is stuck.
const PATIENCE: Duration = Duration::from_secs(30);

/// A pool of so many slots that hold `size` bytes, and nothing beyond them.
fn pool(size: usize, slots: u16) -> (LocalSlabPool, SizeClass) {
  let config = PoolConfig::new()
    .with_classes(&[ClassSpec::at_least(size as u32, slots)])
    .with_heap_fallback(HeapFallback::Never);
  let pool = LocalSlabPool::new(config).unwrap();
  let (class, _) = pool.classes().next().unwrap();
  (pool, class)
}

/// One connection of the server.
struct Peer {
  socket: Option<Socket>,
  /// What has come in, and has not gone out again.
  waiting: VecDeque<RxBuf>,
  sends: bool,
  /// Nothing more comes in.
  over: bool,
  closes: bool,
  /// When something last happened.
  heard: Instant,
}

/// The side that sends everything back.
struct Server {
  ring: Ring,
  class: SizeClass,
  listener: Socket,
  accepts: bool,
  peers: Vec<Peer>,
  /// How often the ring had no operation left, for an accept and for a send.
  full: [u64; 2],
}

impl Server {
  fn new(listener: TcpListener) -> Self {
    let (pool, class) = pool(4096, BUFFERS);
    // Every connection can receive, but only half of them can send at the same time.
    let ops = CONNECTIONS + CONNECTIONS / 2 + 1;
    let config = RingConfig::new(ops as u32, CONNECTIONS as u32 + 1).with_rx(8);
    let mut ring = Ring::new(&config, &pool).unwrap();
    let listener = ring.adopt(listener.into()).unwrap();
    let peers = (0..CONNECTIONS).map(|_| Peer {
      socket: None,
      waiting: VecDeque::with_capacity(BUFFERS.into()),
      sends: false,
      over: false,
      closes: false,
      heard: Instant::now(),
    });
    Self {
      peers: peers.collect(),
      ring,
      class,
      listener,
      accepts: false,
      full: [0; 2],
    }
  }

  /// Serves until somebody wakes the ring.
  fn serve(mut self) {
    let seal = seal(OnAllocation::Count).unwrap();
    while self.turn() {}
    let Self { ring, peers, .. } = self;
    drop(peers);
    ring.finish(Duration::from_secs(1)).unwrap();
    assert_eq!(seal.count(), 0, "the server allocates");
    drop(seal);
    println!("no operation left for accepts and sends: {:?}", self.full);
  }

  /// Returns whether the server goes on.
  fn turn(&mut self) -> bool {
    if !self.accepts {
      match self.ring.accept(self.listener, 0) {
        Ok(_) => self.accepts = true,
        Err(error) => {
          assert_eq!(error, SubmitError::Full);
          self.full[0] += 1;
        }
      }
    }
    self
      .ring
      .turn(Wait::up_to(Duration::from_millis(100)))
      .unwrap();
    let now = Instant::now();
    while let Some(event) = self.ring.next_event() {
      if matches!(event, Event::Woken) {
        return false;
      }
      self.digest(event, now);
    }
    for index in 0..self.peers.len() {
      self.go_on(index);
      // The kernel can keep silent about a reset. So nobody may be quiet for ever.
      if now.duration_since(self.peers[index].heard) > PATIENCE / 3 {
        self.close(index);
      }
    }
    true
  }

  fn digest(&mut self, event: Event, now: Instant) {
    match event {
      Event::Accepted { result, .. } => {
        self.accepts = false;
        let (socket, _) = result.unwrap();
        // The answers go out in several sends.
        set_tcp_nodelay(self.ring.descriptor(socket).unwrap(), true).unwrap();
        let index = self.peers.iter().position(|peer| peer.socket.is_none());
        let index = index.expect("a place for every socket");
        // The accept has just left its operation.
        self.ring.recv(socket, self.class, index as u64).unwrap();
        let peer = &mut self.peers[index];
        peer.socket = Some(socket);
        peer.heard = now;
      }
      Event::Received { token, buf } => {
        let peer = &mut self.peers[token as usize];
        peer.heard = now;
        if !peer.closes {
          peer.waiting.push_back(buf);
        }
      }
      Event::RecvEnded { token, why } => match why {
        RecvEnd::Eof => self.peers[token as usize].over = true,
        RecvEnd::Cancelled => assert!(self.peers[token as usize].closes),
        // A client has gone without a word.
        _ => self.close(token as usize),
      },
      Event::Sent {
        token,
        failed,
        bytes,
        ..
      } => {
        assert!(bytes.is_none(), "the buffer goes back to the kernel");
        let peer = &mut self.peers[token as usize];
        peer.heard = now;
        peer.sends = false;
        if failed.is_some() {
          self.close(token as usize);
        }
      }
      Event::Closed { token } => {
        let peer = &mut self.peers[token as usize];
        assert!(!peer.sends && peer.waiting.is_empty());
        (peer.socket, peer.over, peer.closes) = (None, false, false);
      }
      other => panic!("nobody has asked for that: {other:?}"),
    }
  }

  /// Sends the next buffer back, or closes a connection on which nothing is left to
  /// do.
  fn go_on(&mut self, index: usize) {
    let peer = &mut self.peers[index];
    let Some(socket) = peer.socket else {
      return;
    };
    if peer.sends || peer.closes {
      return;
    }
    let Some(buf) = peer.waiting.pop_front() else {
      if peer.over {
        self.close(index);
      }
      return;
    };
    match self.ring.send(socket, buf, index as u64) {
      Ok(_) => peer.sends = true,
      Err(refused) => {
        assert_eq!(refused.error(), SubmitError::Full);
        let TxBuf::Received(buf) = refused.into_inner() else {
          panic!("not the buffer");
        };
        peer.waiting.push_front(buf);
        self.full[1] += 1;
      }
    }
  }

  fn close(&mut self, index: usize) {
    let peer = &mut self.peers[index];
    if let Some(socket) = peer.socket
      && !peer.closes
    {
      peer.closes = true;
      peer.waiting.clear();
      self.ring.close(socket, index as u64).unwrap();
    }
  }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
  /// It connects, or its message is on its way.
  Waits,
  /// Its message has come back, and the ring still has the memory of it.
  Answered,
  /// It has something to say, and no buffer for that.
  Starves,
  /// It has said that nothing more comes.
  Leaves,
  Closes,
  /// It has nothing more to say.
  Gone,
}

/// One connection of the clients.
#[derive(Clone, Copy, Debug)]
struct Talk {
  socket: Option<Socket>,
  stage: Stage,
  sends: bool,
  /// How many messages it still has for this connection.
  left: u64,
  /// The message: where it lies in the pattern, its length, and how much of it has
  /// come back.
  at: usize,
  len: usize,
  back: usize,
}

/// The side that talks, over all connections.
struct Clients {
  ring: Ring,
  class: SizeClass,
  /// What messages are sent from. There is one slot for two connections.
  out: LocalSlabPool,
  slots: SizeClass,
  address: SocketAddr,
  /// Every message is a piece of this.
  pattern: Vec<u8>,
  /// Buffers that have come in, and were filled with something else. No tool sees
  /// where the kernel writes. So these show whether it writes to memory that it has
  /// given back.
  kept: VecDeque<SlabLease>,
  filler: Vec<u8>,
  talks: Vec<Talk>,
  random: u64,
  begun: u64,
  done: u64,
  /// How often there was no buffer to send from, and how many connections there were.
  starved: u64,
  connected: u64,
}

impl Clients {
  fn new(address: SocketAddr) -> Self {
    let (pool, class) = pool(4096, BUFFERS);
    let (out, slots) = self::pool(LONGEST, CONNECTIONS as u16 / 2);
    let config = RingConfig::new(2 * CONNECTIONS as u32, CONNECTIONS as u32).with_rx(8);
    let talk = Talk {
      socket: None,
      stage: Stage::Gone,
      sends: false,
      left: 0,
      at: 0,
      len: 0,
      back: 0,
    };
    let whole = pool.checkout_slot(class).unwrap().capacity();
    let mut clients = Self {
      ring: Ring::new(&config, &pool).unwrap(),
      class,
      out,
      slots,
      address,
      pattern: Vec::new(),
      kept: VecDeque::with_capacity(KEPT + 1),
      filler: vec![0xA5; whole],
      talks: vec![talk; CONNECTIONS],
      random: 0x9E37_79B9_7F4A_7C15,
      begun: 0,
      done: 0,
      starved: 0,
      connected: 0,
    };
    clients.pattern = (0..4 * LONGEST)
      .map(|_| clients.random(256) as u8)
      .collect();
    clients
  }

  /// A number below `end`.
  fn random(&mut self, end: u64) -> u64 {
    self.random ^= self.random << 13;
    self.random ^= self.random >> 7;
    self.random ^= self.random << 17;
    (self.random >> 8) % end
  }

  fn talk(mut self) {
    let seal = seal(OnAllocation::Count).unwrap();
    for index in 0..CONNECTIONS {
      self.connect(index);
    }
    let (mut progress, mut since) = (0, Instant::now());
    while self.talks.iter().any(|talk| talk.stage != Stage::Gone) {
      self
        .ring
        .turn(Wait::up_to(Duration::from_millis(100)))
        .unwrap();
      while let Some(event) = self.ring.next_event() {
        self.digest(event);
      }
      for index in 0..CONNECTIONS {
        if self.talks[index].stage == Stage::Starves {
          self.say(index);
        }
      }
      if self.done > progress {
        (progress, since) = (self.done, Instant::now());
      }
      let (ring, talks) = (&self.ring, &self.talks);
      assert!(
        since.elapsed() < PATIENCE,
        "stuck after {progress}: {:?}, {talks:?}",
        ring.stats()
      );
    }
    let (done, strays) = (self.done, self.ring.stats().strays);
    self.ring.finish(Duration::from_secs(1)).unwrap();
    for lease in &self.kept {
      assert!(
        lease.data() == self.filler,
        "a write to a buffer that was kept"
      );
    }
    assert_eq!(seal.count(), 0, "the clients allocate");
    drop(seal);
    assert_eq!((done, strays), (MESSAGES, 0));
    println!(
      "{done} messages over {} connections, and {} times no buffer to send from",
      self.connected, self.starved
    );
  }

  fn connect(&mut self, index: usize) {
    let flags = SocketFlags::CLOEXEC;
    let fd = socket_with(AddressFamily::INET, SocketType::STREAM, flags, None).unwrap();
    let socket = self.ring.adopt(fd).unwrap();
    self
      .ring
      .connect(socket, self.address, index as u64)
      .unwrap();
    let left = 1 + self.random(200);
    let talk = &mut self.talks[index];
    (talk.socket, talk.stage, talk.left) = (Some(socket), Stage::Waits, left);
    self.connected += 1;
  }

  /// Sends the next message, or takes leave.
  fn say(&mut self, index: usize) {
    let (len, at) = (self.random(12), self.random(3 * LONGEST as u64) as usize);
    // Most messages are short.
    let len = 1 + self.random(LONGEST as u64 >> len) as usize;
    let rude = self.random(4) == 0;
    let talk = &mut self.talks[index];
    let socket = talk.socket.unwrap();
    if talk.left == 0 || self.begun == MESSAGES {
      talk.stage = Stage::Leaves;
      self.ring.shutdown(socket, Shutdown::Write).unwrap();
      return;
    }
    let Some(mut lease) = self.out.checkout_slot(self.slots) else {
      talk.stage = Stage::Starves;
      self.starved += 1;
      return;
    };
    lease
      .extend_from_slice(&self.pattern[at..at + len])
      .unwrap();
    self.ring.send(socket, lease, index as u64).unwrap();
    (talk.at, talk.len, talk.back) = (at, len, 0);
    (talk.stage, talk.sends) = (Stage::Waits, true);
    talk.left -= 1;
    if talk.left == 0 && rude {
      // It does not even wait for the answer, so this message does not count.
      talk.stage = Stage::Closes;
      self.ring.close(socket, index as u64).unwrap();
    } else {
      self.begun += 1;
    }
  }

  /// Gives a buffer back to the kernel, or fills it with something else, and gives it
  /// to the pool some buffers later.
  fn done_with(&mut self, buf: RxBuf) {
    if self.random(4) > 0 {
      return self.ring.recycle(buf);
    }
    let mut lease = buf.into_lease();
    lease.clear();
    lease.extend_from_slice(&self.filler).unwrap();
    self.kept.push_back(lease);
    if self.kept.len() > KEPT {
      let lease = self.kept.pop_front().unwrap();
      assert!(
        lease.data() == self.filler,
        "a write to a buffer that was kept"
      );
    }
  }

  fn digest(&mut self, event: Event) {
    match event {
      Event::Connected { token, result } => {
        result.unwrap();
        let index = token as usize;
        let socket = self.talks[index].socket.unwrap();
        self.ring.recv(socket, self.class, token).unwrap();
        self.say(index);
      }
      Event::Received { token, buf } => {
        let talk = &mut self.talks[token as usize];
        if talk.stage == Stage::Closes {
          return;
        }
        assert_eq!(talk.stage, Stage::Waits, "more than was sent");
        let end = talk.back + buf.data().len();
        assert!(end <= talk.len, "more than was sent");
        let expected = &self.pattern[talk.at..][talk.back..end];
        assert!(buf.data() == expected, "other bytes: {talk:?}");
        talk.back = end;
        let (whole, sends) = (talk.back == talk.len, talk.sends);
        if whole {
          talk.stage = Stage::Answered;
          self.done += 1;
        }
        self.done_with(buf);
        if whole && !sends {
          self.say(token as usize);
        }
      }
      Event::Sent {
        token,
        failed,
        bytes,
        ..
      } => {
        drop(bytes);
        let talk = &mut self.talks[token as usize];
        talk.sends = false;
        if talk.stage != Stage::Closes {
          assert_eq!(failed, None);
        }
        if talk.stage == Stage::Answered {
          self.say(token as usize);
        }
      }
      Event::RecvEnded { token, why } => {
        let talk = &mut self.talks[token as usize];
        match (talk.stage, why) {
          (Stage::Leaves, RecvEnd::Eof) => {
            talk.stage = Stage::Closes;
            let socket = talk.socket.unwrap();
            self.ring.close(socket, token).unwrap();
          }
          (Stage::Closes, _) => {}
          other => panic!("the server has gone: {other:?}"),
        }
      }
      Event::Closed { token } => {
        let index = token as usize;
        if self.begun < MESSAGES {
          self.connect(index);
        } else {
          self.talks[index].stage = Stage::Gone;
        }
      }
      other => panic!("nobody has asked for that: {other:?}"),
    }
  }
}

#[test]
fn a_million_messages_and_no_allocation() {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let address = listener.local_addr().unwrap();
  let (tell, told) = mpsc::channel::<Waker>();
  let server = thread::spawn(move || {
    let server = Server::new(listener);
    tell.send(server.ring.waker()).unwrap();
    server.serve();
  });
  let waker = told.recv().unwrap();
  Clients::new(address).talk();
  waker.wake();
  server.join().unwrap();
}
