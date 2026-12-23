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
  Open,
  /// It is being closed. No handle names it any more.
  Closing,
  /// It is closed, and its event waits to be read.
  Closed,
}

/// One place.
#[derive(Debug)]
pub(crate) struct Place<F> {
  generation: u32,
  state: State,
  /// How many of its operations have an entry in the kernel, or on the way
  /// there.
  entries: u32,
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
        generation: 0,
        state: State::Free,
        entries: 0,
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

  /// Gives a socket a place. Without a free one it returns the descriptor.
  pub(crate) fn adopt(&mut self, fd: F) -> Result<Key, F> {
    let Some(index) = self.free.first() else {
      return Err(fd);
    };
    self.free.remove(&mut self.places, index, queue);
    let Some(place) = self.places.get_mut(index as usize) else {
      return Err(fd);
    };
    place.state = State::Open;
    place.fd = Some(fd);
    Ok(Key {
      index,
      generation: place.generation,
    })
  }

  /// The place that `key` names, if its socket is open.
  #[inline]
  fn open(&mut self, key: Key) -> Option<&mut Place<F>> {
    self
      .places
      .get_mut(key.index as usize)
      .filter(|place| place.generation == key.generation && place.state == State::Open)
  }

  /// The operations of an open socket.
  #[inline]
  pub(crate) fn ops_of(&mut self, key: Key) -> Option<&mut List> {
    self.open(key).map(|place| &mut place.ops)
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
      .get(key.index as usize)
      .filter(|place| place.generation == key.generation && place.state == State::Open)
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
    place.generation = place.generation.wrapping_add(1);
    let token = place.token;
    self.free.push_first(&mut self.places, index, queue);
    Some(token)
  }
}

#[cfg(test)]
mod tests;
