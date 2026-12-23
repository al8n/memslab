use super::*;

fn table(len: u32) -> OpTable {
  OpTable::new(len).unwrap()
}

fn start(table: &mut OpTable, token: u64) -> Option<Key> {
  table.start(Work::Nop, NONE, None, token, None).ok()
}

#[test]
fn a_key_survives_the_way_through_the_kernel() {
  for (index, generation) in [(0, 0), (1, 0), (0, 1), (u32::MAX, 7), (7, u32::MAX)] {
    let key = Key { index, generation };
    assert_eq!(Key::unpack(key.pack()), key);
  }
  let key = Key {
    index: 5,
    generation: 3,
  };
  assert_eq!(key.pack(), (3 << 32) | 5);
}

#[test]
fn a_slot_has_one_tenant_after_another() {
  let mut table = table(2);
  assert_eq!(table.len(), 2);
  let first = start(&mut table, 10).unwrap();
  let second = start(&mut table, 11).unwrap();
  assert_eq!((first.index, second.index), (0, 1));
  assert_eq!(start(&mut table, 12), None);
  table.submitted(0);
  let over = table.end(0, None).unwrap();
  assert_eq!((over.token, over.work), (10, Work::Nop));
  assert!(table.get(first).is_none());
  // The slot is the first to be used again, and the old key does not name the
  // new tenant.
  let third = start(&mut table, 13).unwrap();
  assert_eq!((third.index, third.generation), (0, 1));
  assert!(table.get(first).is_none());
  assert_eq!(table.get(third).unwrap().token(), 13);
}

#[test]
fn a_generation_wraps() {
  let mut table = table(1);
  table.at_mut(0).unwrap().generation = u32::MAX;
  let last = start(&mut table, 0).unwrap();
  assert_eq!(last.generation, u32::MAX);
  table.submitted(0);
  table.end(0, None).unwrap();
  assert_eq!(start(&mut table, 0).unwrap().generation, 0);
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
    table.start(Work::Nop, 0, Some(list), token, None).unwrap();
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
