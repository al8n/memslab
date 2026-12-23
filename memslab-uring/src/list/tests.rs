use std::collections::VecDeque;

use super::*;

#[derive(Clone, Copy)]
struct Place {
  first: Link,
  second: Link,
}

const PLACE: Place = Place {
  first: Link::NONE,
  second: Link::NONE,
};

fn first(place: &mut Place) -> &mut Link {
  &mut place.first
}

fn second(place: &mut Place) -> &mut Link {
  &mut place.second
}

/// The members in order, found forwards, and checked backwards.
fn members(list: List, places: &mut [Place], link: fn(&mut Place) -> &mut Link) -> Vec<u32> {
  let mut members = Vec::new();
  let (mut before, mut at) = (NONE, list.first);
  while at != NONE {
    let here = *link(&mut places[at as usize]);
    assert_eq!(here.before, before);
    members.push(at);
    (before, at) = (at, here.after);
  }
  assert_eq!(list.last, before);
  assert_eq!(list.is_empty(), members.is_empty());
  assert_eq!(list.first(), members.first().copied());
  members
}

/// Every sequence of a few steps, against a queue that is moved about in full.
#[test]
fn a_list_is_a_queue_that_members_can_leave() {
  const PLACES: u32 = 4;
  let steps = 3 * PLACES;
  let depth = if cfg!(miri) { 3 } else { 6 };
  for sequence in 0..steps.pow(depth) {
    let mut places = [PLACE; PLACES as usize];
    let (mut list, mut model) = (List::EMPTY, VecDeque::new());
    let mut rest = sequence;
    for _ in 0..depth {
      let (step, index) = (rest % steps / PLACES, rest % PLACES);
      rest /= steps;
      let member = model.iter().position(|&member| member == index);
      match (step, member) {
        (0, None) => {
          list.push(&mut places, index, first);
          model.push_back(index);
        }
        (1, None) => {
          list.push_first(&mut places, index, first);
          model.push_front(index);
        }
        (_, Some(position)) => {
          list.remove(&mut places, index, first);
          model.remove(position);
          assert_eq!(places[index as usize].first, Link::NONE);
        }
        _ => {}
      }
      assert_eq!(members(list, &mut places, first), Vec::from(model.clone()));
    }
  }
}

#[test]
fn two_lists_run_through_the_same_places() {
  let mut places = [PLACE; 3];
  let (mut one, mut other) = (List::EMPTY, List::EMPTY);
  for index in 0..3 {
    one.push(&mut places, index, first);
    other.push_first(&mut places, index, second);
  }
  one.remove(&mut places, 1, first);
  assert_eq!(members(one, &mut places, first), [0, 2]);
  assert_eq!(members(other, &mut places, second), [2, 1, 0]);
}

/// A place that the table does not have changes nothing.
#[test]
fn a_place_that_is_not_there_is_ignored() {
  let mut places = [PLACE; 2];
  let mut list = List::EMPTY;
  list.push(&mut places, 1, first);
  list.push(&mut places, 2, first);
  list.push_first(&mut places, NONE, first);
  list.remove(&mut places, 7, first);
  assert_eq!(members(list, &mut places, first), [1]);
}
