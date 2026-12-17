use crate::{DEFAULT_MAX_HEAP_LEN, MIN_POOLED_LEN};

#[test]
fn min_pooled_len_is_256() {
  assert_eq!(MIN_POOLED_LEN, 256);
}

#[test]
fn default_max_heap_len_is_16_mib() {
  assert_eq!(DEFAULT_MAX_HEAP_LEN, 16 * 1024 * 1024);
}
