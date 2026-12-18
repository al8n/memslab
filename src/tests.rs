use crate::{DEFAULT_MAX_HEAP_LEN, DEFAULT_SLOT_ALIGN, MAX_CLASSES, MAX_SLOTS, MIN_POOLED_LEN};

#[test]
fn min_pooled_len_is_256() {
  assert_eq!(MIN_POOLED_LEN, 256);
}

#[test]
fn default_max_heap_len_is_16_mib() {
  assert_eq!(DEFAULT_MAX_HEAP_LEN, 16 * 1024 * 1024);
}

#[test]
fn default_slot_align_is_4096() {
  assert_eq!(DEFAULT_SLOT_ALIGN, 4096);
}

#[test]
fn max_classes_is_8() {
  assert_eq!(MAX_CLASSES, 8);
}

#[test]
fn max_slots_is_32768() {
  assert_eq!(MAX_SLOTS, 32_768);
}
