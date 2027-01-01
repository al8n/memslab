//! The echo server on memslab-uring using `Wait::batch`.
//!
//! Uses `Wait::batch(32, Duration::from_micros(50))` so a turn collects up to 32
//! completions (or stops after 50 µs) instead of waking after the first one.

use std::{collections::VecDeque, net::TcpListener, time::Duration};

use memslab::{ClassSpec, HeapFallback, LocalSlabPool, PoolConfig};
use memslab_uring::{Event, Ring, RingConfig, RxBuf, Socket, Wait};
use memslab_uring_bench::{BUFFERS, CONNECTIONS, SIZE, address, argument, stay_on};
use rustix::net::sockopt::set_tcp_nodelay;

/// The accept has this number, and a connection that of its place.
const ACCEPT: u64 = u64::MAX;

/// Batch wait: up to 32 completions or 50 microseconds.
const BATCH_WAIT: Wait = Wait::batch(32, Duration::from_micros(50));

#[derive(Default)]
struct Peer {
  socket: Option<Socket>,
  /// What came while something else was on its way out.
  waiting: VecDeque<RxBuf>,
  sends: bool,
  /// Nothing more comes in. The place is free when the socket is closed.
  over: bool,
}

fn main() {
  stay_on(argument(2));
  let pool = PoolConfig::new()
    .with_classes(&[ClassSpec::new(SIZE as u32, 2 * BUFFERS)])
    .with_heap_fallback(HeapFallback::Never)
    .with_prefault(true);
  let pool = LocalSlabPool::new(pool).expect("a pool");
  let (class, _) = pool.classes().next().expect("its class");
  let config = RingConfig::new(2 * CONNECTIONS as u32 + 1, CONNECTIONS as u32 + 1);
  let mut ring = Ring::new(&config.with_rx(BUFFERS.into()), &pool).expect("a ring");
  let listener = TcpListener::bind(address()).expect("a free port");
  let listener = ring.adopt(listener.into()).expect("a place");
  ring.accept(listener, ACCEPT).expect("a free operation");
  let mut peers: Vec<Peer> = (0..CONNECTIONS).map(|_| Peer::default()).collect();
  loop {
    ring.turn(BATCH_WAIT).expect("a turn");
    while let Some(event) = ring.next_event() {
      match event {
        Event::Received { token, buf } => {
          let peer = &mut peers[token as usize];
          if peer.sends {
            peer.waiting.push_back(buf);
          } else if let Some(socket) = peer.socket {
            peer.sends = ring.send(socket, buf, token).is_ok();
          }
        }
        Event::Sent { token, failed, .. } => {
          let peer = &mut peers[token as usize];
          peer.sends = false;
          let Some(socket) = peer.socket else {
            continue;
          };
          if failed.is_some() {
            (peer.socket, peer.over) = (None, true);
            peer.waiting.clear();
            let _ = ring.close(socket, token);
          } else if let Some(buf) = peer.waiting.pop_front() {
            peer.sends = ring.send(socket, buf, token).is_ok();
          } else if peer.over {
            peer.socket = None;
            let _ = ring.close(socket, token);
          }
        }
        Event::RecvEnded { token, .. } => {
          let peer = &mut peers[token as usize];
          peer.over = true;
          if !peer.sends
            && let Some(socket) = peer.socket.take()
          {
            let _ = ring.close(socket, token);
          }
        }
        Event::Accepted { result, .. } => {
          ring.accept(listener, ACCEPT).expect("a free operation");
          let (socket, _) = result.expect("a connection");
          let descriptor = ring.descriptor(socket).expect("its descriptor");
          set_tcp_nodelay(descriptor, true).expect("an option of TCP");
          let free = |peer: &Peer| peer.socket.is_none() && !peer.sends && !peer.over;
          let token = peers.iter().position(free).expect("a free place");
          peers[token].socket = Some(socket);
          let receive = ring.recv(socket, class, token as u64);
          receive.expect("a free operation");
        }
        Event::Closed { token } => peers[token as usize].over = false,
        _ => {}
      }
    }
  }
}
