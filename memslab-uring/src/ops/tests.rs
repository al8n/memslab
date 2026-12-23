use super::*;

fn table(len: u32) -> OpTable {
  OpTable::new(len).unwrap()
}

fn start(table: &mut OpTable, token: u64) -> Option<Key> {
  table.start(Work::Nop, NONE, None, token)
}

#[test]
fn a_key_survives_the_way_through_the_kernel() {
  let key = Key::first(5).next().next().next();
  assert_eq!(key.pack(), (3 << 17) | 5);
  assert_eq!((Key::unpack(key.pack()), key.index()), (key, 5));
  let last = Key::SLOTS - 1;
  assert_eq!(Key::first(last).next().index(), last);
}

#[test]
fn a_slot_has_one_tenant_after_another() {
  let mut table = table(2);
  assert_eq!(table.len(), 2);
  let first = start(&mut table, 10).unwrap();
  let second = start(&mut table, 11).unwrap();
  assert_eq!((first.index(), second.index()), (0, 1));
  assert_eq!(start(&mut table, 12), None);
  table.submitted(0);
  let over = table.end(0, None).unwrap();
  assert_eq!((over.token, over.work), (10, Work::Nop));
  assert!(table.get(first).is_none());
  // The slot is the first to be used again, and the old key does not name the
  // new tenant.
  let third = start(&mut table, 13).unwrap();
  assert_eq!(third, first.next());
  assert!(table.get(first).is_none());
  assert_eq!(table.get(third).unwrap().token(), 13);
}

/// After the last generation comes the first one, of the same slot.
#[test]
fn a_generation_wraps() {
  let mut table = table(2);
  let last = Key::unpack((u64::MAX << 17) | 1);
  table.at_mut(1).unwrap().entry = last;
  start(&mut table, 0).unwrap();
  assert_eq!(start(&mut table, 0), Some(last));
  table.submitted(1);
  table.end(1, None).unwrap();
  assert_eq!(start(&mut table, 0), Some(Key::first(1)));
}

/// A second completion for an entry that is over ends nothing, and neither does a
/// late cancel reach the next entry. The handle names the operation all the time.
#[test]
fn each_entry_has_a_number_of_its_own() {
  let mut table = table(1);
  let key = receive(&mut table, 0);
  assert!(table.with_entry(key).is_none(), "it is not in the kernel");
  table.submitted(0);
  assert!(table.with_entry(key).is_some());
  table.entry_over(0);
  table.go_on(0);
  table.submitted(0);
  let number = table.at(0).unwrap().entry();
  assert!(table.get(key).is_some() && table.with_entry(key).is_none());
  assert!(table.get(number).is_none() && table.with_entry(number).is_some());
  table.mark(0);
  table.cancel_sent(0);
  table.cancel_missed(key);
  assert_eq!(table.next_to_cancel(), None);
  table.cancel_missed(number);
  assert_eq!(table.next_to_cancel(), Some(0));
  table.entry_over(0);
  table.end(0, None).unwrap();
  let next = receive(&mut table, 0);
  assert!(next != key && next != number);
}

#[test]
fn a_mark_ends_what_has_no_entry_and_asks_for_the_rest() {
  let mut table = table(4);
  let keys = [0, 1, 2].map(|token| start(&mut table, token).unwrap());
  assert_eq!(table.next_to_submit(), Some(0));
  table.submitted(0);
  assert_eq!(table.next_to_submit(), Some(1));

  table.mark(0);
  table.mark(1);
  assert_eq!(table.next_to_submit(), Some(2));
  assert_eq!(table.next_to_cancel(), Some(0));
  assert_eq!(table.next_ended(), Some(1));
  // A second mark changes nothing.
  table.mark(0);
  table.mark(1);
  assert_eq!(table.next_ended(), Some(1));
  assert!(table.get(keys[0]).unwrap().marked());

  table.end(1, None).unwrap();
  assert_eq!(table.next_ended(), None);
  table.cancel_sent(0);
  assert_eq!(table.next_to_cancel(), None);
  // It was not found, and is still there.
  table.cancel_missed(keys[0]);
  assert_eq!(table.next_to_cancel(), Some(0));
  // It ends while its cancel waits.
  table.end(0, None).unwrap();
  assert_eq!(table.next_to_cancel(), None);
  table.cancel_missed(keys[0]);
  assert_eq!(table.next_to_cancel(), None);
}

/// No marked operation goes on. If one did, the next mark would have to end it. Else
/// it could stay in front of those whose entries are to be written, for ever.
#[test]
fn a_mark_ends_what_has_no_entry_though_it_was_marked_before() {
  let mut table = table(1);
  start(&mut table, 0).unwrap();
  table.submitted(0);
  table.mark(0);
  table.cancel_sent(0);
  table.entry_over(0);
  table.go_on(0);
  assert_eq!(table.next_to_submit(), Some(0));
  table.mark(0);
  assert_eq!(
    (table.next_to_submit(), table.next_ended()),
    (None, Some(0))
  );
  table.end(0, None).unwrap();
  assert_eq!((table.next_ended(), table.next_to_cancel()), (None, None));
}

/// A cancel that comes back late says nothing about the slot's next tenant.
#[test]
fn a_late_cancel_does_not_reach_the_next_tenant() {
  let mut table = table(1);
  let first = start(&mut table, 0).unwrap();
  table.submitted(0);
  table.mark(0);
  table.cancel_sent(0);
  table.end(0, None).unwrap();
  start(&mut table, 1).unwrap();
  table.submitted(0);
  table.mark(0);
  table.cancel_sent(0);
  table.cancel_missed(first);
  assert_eq!(table.next_to_cancel(), None);
}

#[test]
fn the_operations_of_a_socket_are_marked_together() {
  let mut table = table(5);
  let (mut one, mut other) = (List::EMPTY, List::EMPTY);
  for token in 0..5 {
    let list = if token % 2 == 0 { &mut one } else { &mut other };
    table.start(Work::Nop, 0, Some(list), token).unwrap();
  }
  table.submitted(2);
  table.mark_all_of(one);
  let marked: Vec<_> = (0..5)
    .map(|index| table.at(index).unwrap().marked())
    .collect();
  assert_eq!(marked, [true, false, true, false, true]);
  assert_eq!(table.next_to_cancel(), Some(2));
  for index in [0, 4, 2] {
    table.end(index, Some(&mut one)).unwrap();
  }
  assert!(one.is_empty() && !other.is_empty());
  table.mark_all_of(one);
}

fn receive(table: &mut OpTable, group: u8) -> Key {
  table.start(Work::Recv { group }, 0, None, 0).unwrap()
}

/// The states of all slots, in short.
fn states(table: &OpTable) -> Vec<State> {
  table.slots.iter().map(|op| op.state).collect()
}

#[test]
fn receives_wait_in_the_order_in_which_they_came() {
  let mut table = table(6);
  for group in [0, 1, 0, 0, 1, 0] {
    receive(&mut table, group);
  }
  // Some wait before they had an entry, and some after it.
  table.submitted(2);
  table.submitted(4);
  for index in [3, 2, 0, 4, 1] {
    table.wait(index);
  }
  assert_eq!(table.waiting(), 5);
  assert_eq!(
    (table.first_waiting(0), table.first_waiting(1)),
    (Some(3), Some(4))
  );
  assert_eq!(
    (table.first_waiting(2), table.first_waiting(u8::MAX)),
    (None, None)
  );
  assert_eq!(table.next_to_submit(), Some(5));

  table.wake(0, 2);
  assert_eq!((table.waiting(), table.first_waiting(0)), (3, Some(0)));
  let mut order = Vec::new();
  while let Some(index) = table.next_to_submit() {
    table.submitted(index);
    order.push(index);
  }
  assert_eq!(order, [5, 3, 2]);
  // More than wait.
  table.wake(1, 100);
  table.wake(7, 1);
  assert_eq!((table.waiting(), table.first_waiting(1)), (1, None));
  assert_eq!(table.next_to_submit(), Some(4));
}

/// A trial has no group. It stays where it is.
#[test]
fn only_a_receive_waits_for_a_buffer() {
  let mut table = table(1);
  start(&mut table, 0).unwrap();
  table.wait(0);
  table.wait(9);
  assert_eq!((table.waiting(), table.next_to_submit()), (0, Some(0)));
}

#[test]
fn a_receive_that_waits_ends_at_once() {
  let mut table = table(3);
  let keys = [0, 1, 2].map(|_| receive(&mut table, 5));
  for index in 0..3 {
    table.wait(index);
  }
  table.mark(1);
  assert_eq!((table.waiting(), table.next_ended()), (2, Some(1)));
  table.mark(1);
  assert_eq!(table.waiting(), 2);
  table.wake(5, 3);
  assert_eq!(states(&table), [State::Queued, State::Ended, State::Queued]);
  assert!(table.end(1, None).is_some() && table.get(keys[1]).is_none());
  // One whose slot is freed where it waits leaves the line too.
  table.wait(0);
  table.end(0, None).unwrap();
  assert_eq!((table.waiting(), table.first_waiting(5)), (0, None));
}

/// What a marked operation has brought with its last completion comes before its
/// last event.
#[test]
fn an_operation_ends_behind_what_it_has_brought() {
  let mut table = table(2);
  let keys = [0, 1].map(|_| receive(&mut table, 0));
  for index in 0..2 {
    table.submitted(index);
    table.mark(index);
  }
  // The cancel of the first is on its way, that of the second is not.
  table.cancel_sent(0);
  table.end_later(1);
  table.end_later(0);
  assert_eq!(
    (table.next_to_cancel(), table.next_ended()),
    (None, Some(1))
  );
  // The cancel comes back, and has found nothing.
  table.cancel_missed(keys[0]);
  assert_eq!(table.next_to_cancel(), None);
  for index in [1, 0] {
    assert_eq!(table.next_ended(), Some(index));
    table.end(index, None).unwrap();
  }
  assert_eq!(table.next_ended(), None);
}

#[test]
fn failures_count_until_a_byte_comes() {
  let mut table = table(1);
  receive(&mut table, 0);
  assert_eq!([table.failed(0), table.failed(0)], [1, 2]);
  table.has_received(0);
  assert_eq!(table.failed(0), 1);
  table.end(0, None).unwrap();
  receive(&mut table, 0);
  assert_eq!(table.failed(0), 1);
  for _ in 0..300 {
    table.failed(0);
  }
  assert_eq!(table.failed(0), u8::MAX);
}
