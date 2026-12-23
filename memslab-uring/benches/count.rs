//! What the ring itself takes for each step of an echo, for callgrind, which counts the
//! instructions of the program and none of the kernel's.
//!
//! Each step is a function that is not inlined, so callgrind has a line for it. The
//! first numeric argument says how many echoes there are. The program prints how often
//! each step ran. `ci/count_steps.py` puts the two together.

#[cfg(target_os = "linux")]
mod linux {
  use std::{
    env,
    hint::black_box,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
  };

  use memslab::{LocalSlabPool, PoolConfig};
  use memslab_uring::{Event, Ring, RingConfig, RxBuf, Socket, Wait};

  /// Keeps two steps with the same code apart, which the compiler would make into one.
  /// It takes an instruction or two of each.
  #[inline(always)]
  fn apart(step: u8) {
    black_box(step);
  }

  /// A turn that has nothing to tell the kernel, and waits for one completion.
  #[inline(never)]
  fn step_turn_that_waits(ring: &mut Ring) {
    apart(1);
    ring.turn(Wait::forever()).expect("a turn");
  }

  /// A turn that hands over one send, and gets its completion.
  #[inline(never)]
  fn step_turn_with_a_send(ring: &mut Ring) {
    apart(2);
    ring.turn(Wait::forever()).expect("a turn");
  }

  /// From a completion to the bytes.
  #[inline(never)]
  fn step_received(ring: &mut Ring) -> Option<Event> {
    apart(3);
    ring.next_event()
  }

  /// Gives the buffer back to the kernel.
  #[inline(never)]
  fn step_recycle(ring: &mut Ring, buf: RxBuf) {
    apart(4);
    ring.recycle(buf);
  }

  /// Notes a send.
  #[inline(never)]
  fn step_send(ring: &mut Ring, socket: Socket, buf: RxBuf) {
    apart(5);
    ring.send(socket, buf, 2).expect("a free operation");
  }

  /// From a completion to the end of a send, which gives its buffer to the kernel.
  #[inline(never)]
  fn step_sent(ring: &mut Ring) -> Option<Event> {
    apart(6);
    ring.next_event()
  }

  /// Nothing has happened any more.
  #[inline(never)]
  fn step_nothing(ring: &mut Ring) -> Option<Event> {
    apart(7);
    ring.next_event()
  }

  pub fn main() {
    let echoes = env::args().skip(1).find_map(|arg| arg.parse().ok());
    let echoes: u64 = echoes.unwrap_or(10_000);
    let pool = LocalSlabPool::new(PoolConfig::new()).expect("a pool");
    let class = pool.class_for(4096).expect("a class");
    let config = RingConfig::new(1024, 512).with_rx(64);
    let mut ring = Ring::new(&config, &pool).expect("a ring");
    let listener = TcpListener::bind("127.0.0.1:0").expect("a listener");
    let address = listener.local_addr().expect("its address");
    let mut peer = TcpStream::connect(address).expect("a connection");
    let (near, _) = listener.accept().expect("the other end");
    let socket = ring.adopt(near.into()).expect("a place");
    ring.recv(socket, class, 1).expect("a free operation");

    let mut message = [7; 16];
    for _ in 0..echoes {
      peer.write_all(&message).expect("room for it");
      step_turn_that_waits(&mut ring);
      let Some(Event::Received { buf, .. }) = step_received(&mut ring) else {
        panic!("nothing was received");
      };
      assert!(step_nothing(&mut ring).is_none());
      step_send(&mut ring, socket, buf);
      step_turn_with_a_send(&mut ring);
      let sent = step_sent(&mut ring);
      assert!(matches!(sent, Some(Event::Sent { sent: 16, .. })));
      peer.read_exact(&mut message).expect("the echo");

      // The other way of a buffer.
      peer.write_all(&message).expect("room for it");
      ring.turn(Wait::forever()).expect("a turn");
      let Some(Event::Received { buf, .. }) = ring.next_event() else {
        panic!("nothing was received");
      };
      step_recycle(&mut ring, buf);
    }
    for step in [
      "step_turn_that_waits",
      "step_received",
      "step_nothing",
      "step_send",
      "step_turn_with_a_send",
      "step_sent",
      "step_recycle",
    ] {
      println!("{step} {echoes}");
    }
  }
}

fn main() {
  #[cfg(target_os = "linux")]
  linux::main();
}
