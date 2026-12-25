use std::rc::Rc;

use super::*;

/// A descriptor that can be watched: it is open while the test's own handle is
/// not the only one.
type Fd = Rc<()>;

fn is_open(fd: &Fd) -> bool {
  Rc::strong_count(fd) > 1
}

#[test]
fn a_full_table_gives_the_descriptor_back() {
  let mut table = SocketTable::new(2).unwrap();
  let fds = [(); 3].map(|()| Fd::new(()));
  let first = table.adopt(Rc::clone(&fds[0]), false).unwrap();
  let second = table.adopt(Rc::clone(&fds[1]), false).unwrap();
  assert_ne!(first, second);
  let back = table.adopt(Rc::clone(&fds[2]), false).unwrap_err();
  assert!(Rc::ptr_eq(&back, &fds[2]));
  assert!(Rc::ptr_eq(table.descriptor(first).unwrap(), &fds[0]));
}

#[test]
fn a_close_waits_for_the_entries_and_then_for_the_operations() {
  let mut table = SocketTable::new(1).unwrap();
  let fd = Fd::new(());
  let socket = table.adopt(Rc::clone(&fd), false).unwrap();
  // One operation, which the socket's list stands for here.
  let mut links = [Link::NONE];
  let ops = table.ops_of(socket).unwrap();
  ops.push(&mut links, 0, |link| link);
  table.entry_written(0);

  assert!(table.close(socket, 9).is_some());
  table.go_on_closing(0);
  assert!(is_open(&fd) && !table.has_closed());
  // The handle is dead at once.
  assert!(table.descriptor(socket).is_none());
  assert!(table.ops_of(socket).is_none());
  assert!(table.close(socket, 10).is_none());

  table.entry_over(0);
  table.go_on_closing(0);
  assert!(!is_open(&fd) && !table.has_closed());

  table.ops_at(0).unwrap().remove(&mut links, 0, |link| link);
  table.go_on_closing(0);
  assert!(table.has_closed());
  // Nobody has the place before the event was read.
  assert!(table.adopt(Rc::clone(&fd), false).is_err());
  assert_eq!(table.next_closed(), Some(9));
  assert_eq!(table.next_closed(), None);

  let next = table.adopt(Rc::clone(&fd), false).unwrap();
  assert_eq!(next, socket.next());
  assert!(table.descriptor(socket).is_none());
}

#[test]
fn an_open_socket_is_not_closed_by_the_way() {
  let mut table = SocketTable::new(1).unwrap();
  let fd = Fd::new(());
  let socket = table.adopt(Rc::clone(&fd), false).unwrap();
  table.go_on_closing(0);
  table.go_on_closing(7);
  assert!(is_open(&fd) && !table.has_closed());
  assert!(table.descriptor(socket).is_some());
}

#[test]
fn sockets_are_reported_in_the_order_in_which_they_closed() {
  let mut table = SocketTable::new(3).unwrap();
  let keys = [(); 3].map(|()| table.adopt(Fd::new(()), false).unwrap());
  for (socket, token) in [(keys[2], 2), (keys[0], 0), (keys[1], 1)] {
    table.close(socket, token).unwrap();
    table.go_on_closing(socket.index());
  }
  let order = [(); 4].map(|()| table.next_closed());
  assert_eq!(order, [Some(2), Some(0), Some(1), None]);
}

#[test]
fn a_place_is_kept_for_a_connection_that_is_to_come() {
  let mut table = SocketTable::new(2).unwrap();
  let fds = [(); 2].map(|()| Fd::new(()));
  let first = table.reserve().unwrap();
  let second = table.reserve().unwrap();
  assert_eq!(table.reserve(), None);
  assert!(table.adopt(Rc::clone(&fds[0]), false).is_err());
  // There is no socket in it yet, whatever a handle says.
  let early = Key::first(first);
  assert!(table.descriptor(early).is_none() && table.ops_of(early).is_none());
  assert!(table.receives(early).is_none() && table.close(early, 0).is_none());

  let socket = table.settle(first, Rc::clone(&fds[0]), false).unwrap();
  assert!(Rc::ptr_eq(table.descriptor(socket).unwrap(), &fds[0]));
  // The place is taken now, and nobody can have it again or give it up.
  assert!(table.settle(first, Rc::clone(&fds[1]), false).is_err());
  table.give_up(first);
  assert!(table.descriptor(socket).is_some());

  table.give_up(second);
  table.give_up(second);
  table.give_up(9);
  assert!(table.settle(second, Rc::clone(&fds[1]), false).is_err());
  assert!(table.settle(9, Rc::clone(&fds[1]), false).is_err());
  assert!(table.adopt(Rc::clone(&fds[1]), false).is_ok());
  assert_eq!(table.reserve(), None);
}

/// What an open socket does: whether it receives, and whether it sends.
fn does(table: &mut SocketTable<Fd>, socket: Key) -> Option<(bool, bool)> {
  table.receives(socket).zip(table.sends(socket))
}

#[test]
fn a_new_socket_neither_receives_nor_sends() {
  let mut table = SocketTable::new(1).unwrap();
  let socket = table.adopt(Fd::new(()), false).unwrap();
  assert_eq!(does(&mut table, socket), Some((false, false)));
  for index in [0, 1] {
    table.set_receives(index, true);
  }
  assert_eq!(does(&mut table, socket), Some((true, false)));
  for index in [0, 1] {
    table.set_sends(index, true);
  }
  table.set_receives(0, false);
  assert_eq!(does(&mut table, socket), Some((false, true)));
  table.set_receives(0, true);
  table.close(socket, 0).unwrap();
  assert_eq!((table.receives(socket), table.sends(socket)), (None, None));
  table.go_on_closing(0);
  table.next_closed().unwrap();
  let next = table.adopt(Fd::new(()), false).unwrap();
  assert_eq!(does(&mut table, next), Some((false, false)));
}

/// Only TCP receives with an entry that goes on, and not after its direction was
/// ended. The next tenant of a place says anew what it is.
#[test]
fn a_socket_is_tcp_or_not() {
  let mut table = SocketTable::new(1).unwrap();
  for tcp in [true, false, true] {
    let socket = table.adopt(Fd::new(()), tcp).unwrap();
    assert_eq!((table.is_tcp(0), table.is_tcp(1)), (tcp, false));
    assert_eq!((table.goes_on(0), table.goes_on(1)), (tcp, false));
    table.shut(0);
    assert_eq!((table.is_tcp(0), table.goes_on(0)), (tcp, false));
    table.close(socket, 0).unwrap();
    table.go_on_closing(0);
    table.next_closed().unwrap();
  }
}
