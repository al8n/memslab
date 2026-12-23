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
