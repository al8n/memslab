//! What the echo servers have in common, so that they differ in nothing but the way in
//! which they wait for their sockets.
//!
//! Each takes a port and a core: `echo-<name> <port> <core>`. It binds itself to the
//! core before it does anything else, and serves until it is killed.

#![cfg(target_os = "linux")]

use std::{
  env,
  net::{Ipv4Addr, SocketAddr},
};

use rustix::thread::{CpuSet, sched_setaffinity};

/// How large a receive buffer is.
pub const SIZE: usize = 4096;

/// How many of them a server with a pool has.
pub const BUFFERS: u16 = 1024;

/// The most connections that a server with tables has to hold. A shell allows 1,024
/// descriptors unless it was told otherwise.
pub const CONNECTIONS: usize = 1000;

/// The argument at `index`, which is a number.
pub fn argument(index: usize) -> usize {
  let text = env::args().nth(index);
  let text = text.unwrap_or_else(|| panic!("argument {index} is missing"));
  text
    .parse()
    .unwrap_or_else(|_| panic!("argument {index} is no number: {text}"))
}

/// Where the first argument says that the server is.
pub fn address() -> SocketAddr {
  (Ipv4Addr::LOCALHOST, argument(1) as u16).into()
}

/// Lets this thread run on `core` alone.
pub fn stay_on(core: usize) {
  let mut cores = CpuSet::new();
  cores.set(core);
  sched_setaffinity(None, &cores).expect("a core that is there");
}
