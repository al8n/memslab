//! A program that has another allocator. A seal would be worth nothing there.

use memslab_seal::{NotInstalled, OnAllocation, exempt, seal};

#[test]
fn a_seal_that_nobody_would_check_is_refused() {
  for on_allocation in [OnAllocation::Count, OnAllocation::Abort] {
    assert_eq!(seal(on_allocation).err(), Some(NotInstalled));
  }
  // Nothing has changed for the thread.
  assert_eq!(exempt(|| Box::new(3)), Box::new(3));
  assert!(
    NotInstalled
      .to_string()
      .contains("not the global allocator")
  );
}
