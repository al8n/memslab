//! The client: many connections, each of which sends a message, waits for all of it to
//! come back, and sends the next one.
//!
//! `load <port> <connections> <size> <seconds> <core>...`, with a thread on each core.
//! It prints one line: the messages of a second, and the times that half, 99 and 99.9
//! of a hundred messages took at the most, in microseconds.
//!
//! It waits with epoll, which none of the servers does.

use std::{
  env,
  io::{ErrorKind, Read, Write},
  net::TcpStream,
  os::fd::AsFd,
  sync::Barrier,
  thread,
  time::{Duration, Instant},
};

use hdrhistogram::Histogram;
use memslab_uring_bench::{address, argument, stay_on};
use rustix::{
  buffer::spare_capacity,
  event::{Timespec, epoll},
};

struct Talk {
  stream: TcpStream,
  /// How much of its message has come back.
  back: usize,
  since: Instant,
}

impl Talk {
  fn say(&mut self, message: &[u8]) {
    (self.back, self.since) = (0, Instant::now());
    let sent = self.stream.write(message).expect("the server is there");
    assert_eq!(sent, message.len(), "a socket holds more than a message");
  }
}

/// Talks over `count` connections for `seconds`, after a second to warm up.
fn talk(core: usize, count: usize, size: usize, seconds: u64, start: &Barrier) -> Histogram<u64> {
  stay_on(core);
  let message = vec![0x5A; size];
  let mut buf = vec![0; size];
  let mut times = Histogram::new(3).expect("a histogram");
  let poll = epoll::create(epoll::CreateFlags::CLOEXEC).expect("an epoll");
  let mut talks: Vec<Talk> = (0..count)
    .map(|index| {
      let stream = TcpStream::connect(address()).expect("the server is there");
      stream.set_nodelay(true).expect("an option of TCP");
      stream.set_nonblocking(true).expect("an option of a socket");
      let data = epoll::EventData::new_u64(index as u64);
      epoll::add(&poll, stream.as_fd(), data, epoll::EventFlags::IN).expect("a place");
      Talk {
        stream,
        back: 0,
        since: Instant::now(),
      }
    })
    .collect();
  start.wait();
  let begin = Instant::now() + Duration::from_secs(1);
  let end = begin + Duration::from_secs(seconds);
  for talk in &mut talks {
    talk.say(&message);
  }
  let mut events = Vec::with_capacity(1024);
  let patience = Timespec {
    tv_sec: 5,
    tv_nsec: 0,
  };
  loop {
    events.clear();
    let ready = epoll::wait(&poll, spare_capacity(&mut events), Some(&patience));
    assert!(
      ready.expect("events") > 0,
      "the server says nothing any more"
    );
    let now = Instant::now();
    if now >= end {
      return times;
    }
    for event in &events {
      let talk = &mut talks[event.data.u64() as usize];
      match talk.stream.read(&mut buf[talk.back..]) {
        Ok(0) => panic!("the server has closed a connection"),
        Ok(count) => talk.back += count,
        Err(error) if error.kind() == ErrorKind::WouldBlock => continue,
        Err(error) => panic!("{error}"),
      }
      if talk.back == size {
        if now >= begin {
          let time = talk.since.elapsed().as_nanos() as u64;
          times.record(time).expect("a histogram that grows");
        }
        talk.say(&message);
      }
    }
  }
}

fn main() {
  let (connections, size, seconds) = (argument(2), argument(3), argument(4));
  let cores: Vec<usize> = (5..env::args().len()).map(argument).collect();
  assert!(connections >= cores.len(), "each thread needs a connection");
  let start = Barrier::new(cores.len());
  let mut times = Histogram::<u64>::new(3).expect("a histogram");
  thread::scope(|scope| {
    let threads: Vec<_> = (0..cores.len())
      .map(|index| {
        let count = (connections + index) / cores.len();
        let (core, start) = (cores[index], &start);
        scope.spawn(move || talk(core, count, size, seconds as u64, start))
      })
      .collect();
    for thread in threads {
      times += &thread.join().expect("a thread that has not failed");
    }
  });
  let micros = |quantile| times.value_at_quantile(quantile) as f64 / 1000.0;
  println!(
    "{} {:.1} {:.1} {:.1}",
    times.len() / seconds as u64,
    micros(0.5),
    micros(0.99),
    micros(0.999)
  );
}
