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
  let first = table.adopt(Rc::clone(&fds[0])).unwrap();
  let second = table.adopt(Rc::clone(&fds[1])).unwrap();
  assert_ne!(first, second);
  let back = table.adopt(Rc::clone(&fds[2])).unwrap_err();
  assert!(Rc::ptr_eq(&back, &fds[2]));
  assert!(Rc::ptr_eq(table.descriptor(first).unwrap(), &fds[0]));
}

#[test]
fn a_close_waits_for_the_entries_and_then_for_the_operations() {
  let mut table = SocketTable::new(1).unwrap();
  let fd = Fd::new(());
  let socket = table.adopt(Rc::clone(&fd)).unwrap();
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
  assert!(table.adopt(Rc::clone(&fd)).is_err());
  assert_eq!(table.next_closed(), Some(9));
  assert_eq!(table.next_closed(), None);

  let next = table.adopt(Rc::clone(&fd)).unwrap();
  assert_eq!((next.index, next.generation), (0, 1));
  assert!(table.descriptor(socket).is_none());
}

#[test]
fn an_open_socket_is_not_closed_by_the_way() {
  let mut table = SocketTable::new(1).unwrap();
  let fd = Fd::new(());
  let socket = table.adopt(Rc::clone(&fd)).unwrap();
  table.go_on_closing(0);
  table.go_on_closing(7);
  assert!(is_open(&fd) && !table.has_closed());
  assert!(table.descriptor(socket).is_some());
}

#[test]
fn sockets_are_reported_in_the_order_in_which_they_closed() {
  let mut table = SocketTable::new(3).unwrap();
  let keys = [(); 3].map(|()| table.adopt(Fd::new(())).unwrap());
  for (socket, token) in [(keys[2], 2), (keys[0], 0), (keys[1], 1)] {
    table.close(socket, token).unwrap();
    table.go_on_closing(socket.index);
  }
  let order = [(); 4].map(|()| table.next_closed());
  assert_eq!(order, [Some(2), Some(0), Some(1), None]);
}
