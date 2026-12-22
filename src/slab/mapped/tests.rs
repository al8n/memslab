use core::alloc::Layout;
use std::vec::Vec;

use rustix::param::page_size;

use super::Memory;

fn layout(size: usize, align: usize) -> Layout {
  Layout::from_size_align(size, align).unwrap()
}

/// `len` bytes of `memory` from `offset` on, read through a raw pointer. The
/// caller wrote them.
fn read(memory: &Memory, offset: usize, len: usize) -> Vec<u8> {
  (offset..offset + len)
    .map(|offset| {
      // SAFETY: `offset < len()`, by every call in these tests.
      let byte = unsafe { memory.base().add(offset) };
      // SAFETY: the byte lies in the arena, which is live, and was written.
      unsafe { byte.read() }
    })
    .collect()
}

#[test]
fn an_arena_starts_where_it_was_asked_to() {
  let page = page_size();
  for align in [1, page, 64 << 10, 2 << 20, 64 << 20] {
    // Three of each at once: the kernel lays them out side by side, so the
    // surplus of one may border on the next.
    let arenas: Vec<Memory> = (1..=3)
      .map(|pages| Memory::new(layout(pages * page, align)).unwrap())
      .collect();
    for (memory, pages) in arenas.iter().zip(1..) {
      assert!(memory.base().addr().get().is_multiple_of(align.max(page)));
      assert_eq!((memory.len(), memory.page()), (pages * page, page));
      for offset in [0, memory.len() - 1] {
        // SAFETY: `offset < len()`.
        let byte = unsafe { memory.base().add(offset) };
        // SAFETY: the byte lies in the arena, which is live and writable.
        unsafe { byte.write(0xA5) };
        assert_eq!(read(memory, offset, 1), [0xA5]);
      }
    }
    for memory in &arenas {
      // SAFETY: nothing uses the arena after this, and it is released once.
      unsafe { memory.release() };
    }
  }
}

#[test]
fn a_length_is_rounded_up_to_whole_pages() {
  let page = page_size();
  let memory = Memory::new(layout(page + 1, 1)).unwrap();
  assert_eq!(memory.len(), 2 * page);
  // SAFETY: nothing uses the arena after this, and it is released once.
  unsafe { memory.release() };
}

/// More than any Linux gives a process.
#[cfg(target_pointer_width = "64")]
#[test]
fn new_refuses_what_the_system_does() {
  assert!(Memory::new(layout(1 << 62, 4096)).is_none());
  assert!(Memory::new(layout(4096, 1 << 62)).is_none());
}

#[test]
fn discard_takes_whole_pages_only() {
  let page = page_size();
  let memory = Memory::new(layout(4 * page, page)).unwrap();
  // SAFETY: the arena is live and writable for `len()` bytes.
  unsafe { memory.base().write_bytes(0xA5, memory.len()) };
  for refused in [
    0..page - 1,
    0..page + 1,
    1..page,
    page / 2..page * 2,
    0..5 * page,
    4 * page..5 * page,
  ] {
    // SAFETY: nothing refers to the arena.
    let gone = unsafe { memory.discard(refused.clone()) };
    assert!(!gone, "{refused:?}");
  }
  assert!(read(&memory, 0, 4 * page).iter().all(|&byte| byte == 0xA5));
  // SAFETY: nothing refers to the arena.
  let gone = unsafe { memory.discard(page..3 * page) };
  assert!(gone);
  let bytes = read(&memory, 0, 4 * page);
  let (kept, rest) = bytes.split_at(page);
  let (zeroed, after) = rest.split_at(2 * page);
  assert!(kept.iter().chain(after).all(|&byte| byte == 0xA5));
  assert!(zeroed.iter().all(|&byte| byte == 0));
  // The pages can be written again.
  // SAFETY: the arena is live and writable for `len()` bytes.
  unsafe { memory.base().write_bytes(0x5A, memory.len()) };
  assert_eq!(read(&memory, page, 1), [0x5A]);
  // SAFETY: nothing uses the arena after this, and it is released once.
  unsafe { memory.release() };
}
