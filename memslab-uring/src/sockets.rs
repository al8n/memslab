//! The socket table.
//!
//! A socket's descriptor is closed only when no entry names it, neither in the
//! kernel nor in the queue of submissions. Descriptor numbers belong to the
//! whole process, and a closed one is soon given to something else: an entry
//! that ran after the close could reach another thread's socket.
//!
//! So a socket that is closed goes through three steps: its operations are
//! marked, its descriptor closes with the last of their entries, and its own
//! event comes after the last of their events.
//!
//! A connection that is still to be accepted has its place from the start. So
//! there is always room for one that the kernel has accepted.

use crate::{
  error::OutOfMemory,
  list::{Link, List},
  ops::Key,
  table::reserve,
};

/// Where a socket is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
  /// The place has no tenant.
  Free,
  /// It is kept for a connection that is still to be accepted.
  Reserved,
  Open,
  /// It is being closed. No handle names it any more.
  Closing,
  /// It is closed, and its event waits to be read.
  Closed,
}

/// One place.
#[derive(Debug)]
pub(crate) struct Place<F> {
  /// The key of its tenant, or of the next one.
  key: Key,
  state: State,
  /// How many of its operations have an entry in the kernel, or on the way
  /// there.
  entries: u32,
  /// Whether it is TCP.
  tcp: bool,
  /// Whether the ring has ended the direction in which it receives.
  shut: bool,
  /// Whether one of its operations receives, and whether one sends.
  receives: bool,
  sends: bool,
  fd: Option<F>,
  /// The caller's own number for the close.
  token: u64,
  /// Its operations, until their last events are handed out.
  ops: List,
  /// Its neighbours among the free places, or among those that are closed.
  queue: Link,
}

#[inline]
fn queue<F>(place: &mut Place<F>) -> &mut Link {
  &mut place.queue
}

/// The places, and the lists that run through them.
#[derive(Debug)]
pub(crate) struct SocketTable<F> {
  places: Vec<Place<F>>,
  free: List,
  closed: List,
}

impl<F> SocketTable<F> {
  /// A table of `len` free places.
  pub(crate) fn new(len: u32) -> Result<Self, OutOfMemory> {
    let mut places = reserve(len)?;
    let mut free = List::EMPTY;
    for index in 0..len {
      if places.len() == places.capacity() {
        break;
      }
      places.push(Place {
        key: Key::first(index),
        state: State::Free,
        entries: 0,
        tcp: false,
        shut: false,
        receives: false,
        sends: false,
        fd: None,
        token: 0,
        ops: List::EMPTY,
        queue: Link::NONE,
      });
      free.push(&mut places, index, queue);
    }
    Ok(Self {
      places,
      free,
      closed: List::EMPTY,
    })
  }

  /// Gives a socket a place, and notes whether it is `tcp`. Without a free place
  /// it returns the descriptor.
  pub(crate) fn adopt(&mut self, fd: F, tcp: bool) -> Result<Key, F> {
    match self.reserve() {
      Some(index) => self.settle(index, fd, tcp),
      None => Err(fd),
    }
  }

  /// Keeps a free place for a socket that is still to come.
  pub(crate) fn reserve(&mut self) -> Option<u32> {
    let index = self.free.first()?;
    self.free.remove(&mut self.places, index, queue);
    self.places.get_mut(index as usize)?.state = State::Reserved;
    Some(index)
  }

  /// Gives a socket the place at `index`, which was kept for it, and notes
  /// whether it is `tcp`. If the place was not kept, this returns the descriptor.
  pub(crate) fn settle(&mut self, index: u32, fd: F, tcp: bool) -> Result<Key, F> {
    let Some(place) = self
      .places
      .get_mut(index as usize)
      .filter(|place| place.state == State::Reserved)
    else {
      return Err(fd);
    };
    place.state = State::Open;
    place.tcp = tcp;
    place.shut = false;
    place.receives = false;
    place.sends = false;
    place.fd = Some(fd);
    Ok(place.key)
  }

  /// Gives back the place at `index`, which was kept for a socket that does not
  /// come.
  pub(crate) fn give_up(&mut self, index: u32) {
    if let Some(place) = self.places.get_mut(index as usize)
      && place.state == State::Reserved
    {
      place.state = State::Free;
      self.free.push_first(&mut self.places, index, queue);
    }
  }

  /// The place that `key` names, if its socket is open.
  #[inline]
  fn open(&mut self, key: Key) -> Option<&mut Place<F>> {
    self
      .places
      .get_mut(key.index() as usize)
      .filter(|place| place.key == key && place.state == State::Open)
  }

  /// The operations of an open socket.
  #[inline]
  pub(crate) fn ops_of(&mut self, key: Key) -> Option<&mut List> {
    self.open(key).map(|place| &mut place.ops)
  }

  /// Whether an operation of an open socket receives.
  #[inline]
  pub(crate) fn receives(&mut self, key: Key) -> Option<bool> {
    self.open(key).map(|place| place.receives)
  }

  /// Notes whether an operation of the socket at `index` receives.
  #[inline]
  pub(crate) fn set_receives(&mut self, index: u32, receives: bool) {
    if let Some(place) = self.places.get_mut(index as usize) {
      place.receives = receives;
    }
  }

  /// Whether an operation of an open socket sends.
  #[inline]
  pub(crate) fn sends(&mut self, key: Key) -> Option<bool> {
    self.open(key).map(|place| place.sends)
  }

  /// Notes whether an operation of the socket at `index` sends.
  #[inline]
  pub(crate) fn set_sends(&mut self, index: u32, sends: bool) {
    if let Some(place) = self.places.get_mut(index as usize) {
      place.sends = sends;
    }
  }

  /// Whether the socket at `index` is TCP.
  #[inline]
  pub(crate) fn is_tcp(&self, index: u32) -> bool {
    self
      .places
      .get(index as usize)
      .is_some_and(|place| place.tcp)
  }

  /// Notes that the direction in which the socket at `index` receives has ended, by
  /// this side's will.
  #[inline]
  pub(crate) fn shut(&mut self, index: u32) {
    if let Some(place) = self.places.get_mut(index as usize) {
      place.shut = true;
    }
  }

  /// Whether one entry may receive from the socket at `index` again and again. It
  /// finds the end behind the last bytes only if the socket says there that there is
  /// more. TCP does, when its peer has set that end.
  #[inline]
  pub(crate) fn goes_on(&self, index: u32) -> bool {
    self
      .places
      .get(index as usize)
      .is_some_and(|place| place.tcp && !place.shut)
  }

  /// The operations of the socket at `index`, open or not.
  #[inline]
  pub(crate) fn ops_at(&mut self, index: u32) -> Option<&mut List> {
    self
      .places
      .get_mut(index as usize)
      .map(|place| &mut place.ops)
  }

  /// The descriptor of an open socket.
  #[inline]
  pub(crate) fn descriptor(&self, key: Key) -> Option<&F> {
    self
      .places
      .get(key.index() as usize)
      .filter(|place| place.key == key && place.state == State::Open)
      .and_then(|place| place.fd.as_ref())
  }

  /// The descriptor of the socket at `index`, for an entry of one of its
  /// operations.
  #[inline]
  pub(crate) fn descriptor_at(&self, index: u32) -> Option<&F> {
    self
      .places
      .get(index as usize)
      .and_then(|place| place.fd.as_ref())
  }

  /// An entry names the descriptor of the socket at `index`.
  #[inline]
  pub(crate) fn entry_written(&mut self, index: u32) {
    if let Some(place) = self.places.get_mut(index as usize) {
      place.entries = place.entries.saturating_add(1);
    }
  }

  /// One of the entries that named the descriptor of the socket at `index` is
  /// over: its last completion was read.
  #[inline]
  pub(crate) fn entry_over(&mut self, index: u32) {
    if let Some(place) = self.places.get_mut(index as usize) {
      place.entries = place.entries.saturating_sub(1);
    }
  }

  /// Begins to close a socket. From now on no handle names it. Returns its
  /// operations, which are to be marked, or nothing if `key` names no open
  /// socket.
  pub(crate) fn close(&mut self, key: Key, token: u64) -> Option<List> {
    let place = self.open(key)?;
    place.state = State::Closing;
    place.token = token;
    Some(place.ops)
  }

  /// Goes on with the close of the socket at `index`, if it is being closed:
  /// closes the descriptor once no entry names it, and lets the event come once
  /// no operation is left.
  pub(crate) fn go_on_closing(&mut self, index: u32) {
    let Some(place) = self.places.get_mut(index as usize) else {
      return;
    };
    // CANARY: the descriptor closes although entries name it.
    let named = place.entries > 0 && !cfg!(memslab_uring_canary_close);
    if place.state != State::Closing || named {
      return;
    }
    place.fd = None;
    if place.ops.is_empty() {
      place.state = State::Closed;
      self.closed.push(&mut self.places, index, queue);
    }
  }

  /// Whether the event of a close waits to be read.
  #[inline]
  pub(crate) fn has_closed(&self) -> bool {
    !self.closed.is_empty()
  }

  /// Takes the event of the oldest close: the caller's number for it. The place
  /// is free from now on.
  pub(crate) fn next_closed(&mut self) -> Option<u64> {
    let index = self.closed.first()?;
    self.closed.remove(&mut self.places, index, queue);
    let place = self.places.get_mut(index as usize)?;
    place.state = State::Free;
    place.key = place.key.next();
    let token = place.token;
    self.free.push_first(&mut self.places, index, queue);
    Some(token)
  }
}

#[cfg(test)]
mod tests;
