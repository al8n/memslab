//! `commit_ok` on addresses alone: no allocation is made, so the full-spare
//! case, whose spare starts at the first byte past the buffer, is written as
//! the numbers it is.

use super::commit_ok;

/// A pointer to `addr` with no provenance: it is compared, never read.
fn a(addr: usize) -> *const u8 {
  core::ptr::without_provenance::<u8>(addr)
}

// Kills a mutant that drops `&& ret_len <= spare_len`.
#[test]
fn commit_ok_refuses_overlong_at_equal_start_with_empty_spare() {
  assert!(!commit_ok(a(0x1000), 0, a(0x1000), 16));
}

// Kills a mutant that drops `&& ret_len <= spare_len`.
#[test]
fn commit_ok_refuses_overlong_at_equal_start() {
  assert!(!commit_ok(a(0x1000), 8, a(0x1000), 9));
}

// Kills a mutant that turns `<=` into `<`.
#[test]
fn commit_ok_accepts_exact_and_shorter_prefixes() {
  assert!(commit_ok(a(0x1000), 8, a(0x1000), 8));
  assert!(commit_ok(a(0x1000), 8, a(0x1000), 1));
  assert!(commit_ok(a(0x1000), 8, a(0x1000), 0));
}

// Kills a mutant that turns `<=` into `<`.
#[test]
fn commit_ok_accepts_empty_at_equal_start_with_empty_spare() {
  assert!(commit_ok(a(0x1000), 0, a(0x1000), 0));
}

// Kills a mutant that drops the address test.
#[test]
fn commit_ok_refuses_another_start() {
  assert!(!commit_ok(a(0x1000), 8, a(0x1001), 1));
  assert!(!commit_ok(a(0x1000), 8, a(0x0fff), 1));
  assert!(!commit_ok(a(0x1000), 8, a(0x2000), 0));
}
