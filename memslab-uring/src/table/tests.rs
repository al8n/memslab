use core::cell::Cell;

use super::*;

#[test]
fn a_table_has_all_of_its_room_at_once() {
  let places = reserve::<u64>(5).unwrap();
  assert!(places.is_empty() && places.capacity() >= 5);
}

/// The size overflows before any allocator is asked. One that is asked may say
/// yes to more memory than there is.
#[test]
fn a_table_that_does_not_fit_is_refused() {
  type Large = [u8; 1 << (usize::BITS - 20)];
  let refused = reserve::<Large>(u32::MAX).unwrap_err();
  assert_eq!(refused, OutOfMemory::new(usize::MAX));
}

thread_local! {
  static DROPS: Cell<u32> = const { Cell::new(0) };
}

/// It takes no memory. So a test can leak it, and no leak check finds that.
struct Witness;

impl Drop for Witness {
  fn drop(&mut self) {
    DROPS.set(DROPS.get() + 1);
  }
}

#[test]
fn what_is_held_is_leaked_and_what_is_let_go_is_dropped() {
  let mut places = Held::new(vec![Witness, Witness]);
  places.hold(true);
  drop(places);
  assert_eq!(DROPS.get(), 0);

  let mut places = Held::new(vec![Witness, Witness]);
  places.hold(true);
  places.hold(false);
  assert_eq!((places.len(), places.iter_mut().count()), (2, 2));
  drop(places);
  assert_eq!(DROPS.get(), 2);
}
