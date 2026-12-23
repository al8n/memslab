//! A program whose allocator can be sealed.

use std::{
  env,
  hint::black_box,
  panic::{self, AssertUnwindSafe},
  process::Command,
  sync::atomic::{AtomicBool, Ordering},
  thread,
};

use memslab_seal::{OnAllocation, Sealable, exempt, seal};

#[global_allocator]
static ALLOCATOR: Sealable = Sealable::system();

/// One allocation, and a free.
fn allocate() {
  drop(black_box(Vec::<u8>::with_capacity(black_box(100))));
}

#[test]
fn a_seal_counts_what_the_thread_allocates() {
  allocate();
  let mut vec = Vec::with_capacity(4);
  let seal = seal(OnAllocation::Count).unwrap();
  assert_eq!(seal.count(), 0);
  vec.extend_from_slice(&[1_u8; 4]);
  assert_eq!(seal.count(), 0);
  // It grows, which is a reallocation.
  vec.push(5);
  assert_eq!(seal.count(), 1);
  drop(black_box(vec));
  assert_eq!(seal.count(), 1);
  allocate();
  assert_eq!(seal.count(), 2);
  // Memory that is zeroed comes by another way.
  drop(black_box(vec![0_u8; black_box(100)]));
  assert_eq!(seal.count(), 3);
}

#[test]
fn a_seal_holds_until_it_is_dropped() {
  let outer = seal(OnAllocation::Count).unwrap();
  allocate();
  let inner = seal(OnAllocation::Count).unwrap();
  allocate();
  assert_eq!((outer.count(), inner.count()), (2, 1));
  drop(inner);
  allocate();
  assert_eq!(outer.count(), 3);
  drop(outer);
  allocate();
  let again = seal(OnAllocation::Count).unwrap();
  assert_eq!(again.count(), 0);
}

#[test]
fn an_exempt_call_may_allocate() {
  let seal = seal(OnAllocation::Count).unwrap();
  let made = exempt(|| {
    allocate();
    exempt(allocate);
    allocate();
    7
  });
  assert_eq!((made, seal.count()), (7, 0));
  allocate();
  assert_eq!(seal.count(), 1);
  // The seal is back after a panic too.
  let caught: thread::Result<()> =
    panic::catch_unwind(|| exempt(|| panic!("inside of an exempt call")));
  assert!(caught.is_err());
  assert_eq!(seal.count(), 1);
  allocate();
  assert_eq!(seal.count(), 2);
}

/// The message of a panic takes memory, and somebody has to read it.
#[test]
fn a_panic_may_allocate() {
  let seal = seal(OnAllocation::Count).unwrap();
  let number = black_box(5);
  let caught: thread::Result<()> =
    panic::catch_unwind(AssertUnwindSafe(|| panic!("a panic with a {number}")));
  assert_eq!(seal.count(), 0);
  let message = caught.unwrap_err().downcast::<String>().unwrap();
  assert_eq!(*message, "a panic with a 5");
  allocate();
  assert_eq!(seal.count(), 1);
}

#[test]
fn another_thread_allocates_as_it_likes() {
  static GO: AtomicBool = AtomicBool::new(false);
  static DONE: AtomicBool = AtomicBool::new(false);
  let other = thread::spawn(|| {
    while !GO.load(Ordering::Acquire) {
      thread::yield_now();
    }
    allocate();
    DONE.store(true, Ordering::Release);
  });
  let seal = seal(OnAllocation::Count).unwrap();
  GO.store(true, Ordering::Release);
  while !DONE.load(Ordering::Acquire) {
    thread::yield_now();
  }
  assert_eq!(seal.count(), 0);
  drop(seal);
  other.join().unwrap();
}

/// This test runs once more in a process of its own, which ends at the allocation.
#[cfg_attr(miri, ignore = "miri starts no process")]
#[test]
fn an_allocation_can_end_the_process() {
  const CHILD: &str = "MEMSLAB_SEAL_CHILD";
  if env::var_os(CHILD).is_some() {
    // On macOS the lock of the standard error output allocates when it is first
    // taken.
    eprintln!("open");
    let _seal = seal(OnAllocation::Abort).unwrap();
    exempt(allocate);
    eprintln!("sealed");
    allocate();
    eprintln!("not reached");
    return;
  }
  let output = Command::new(env::current_exe().unwrap())
    .args([
      "--exact",
      "an_allocation_can_end_the_process",
      "--nocapture",
    ])
    .env(CHILD, "1")
    .output()
    .unwrap();
  let said = String::from_utf8_lossy(&output.stderr);
  assert!(!output.status.success(), "{said}");
  let end = "sealed\na sealed thread allocates: 100 bytes\n";
  assert!(said.replace("\r\n", "\n").ends_with(end), "{said}");
}
