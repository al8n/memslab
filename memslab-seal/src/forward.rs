//! [`Sealable`] as an allocator: every call notes who asks, and goes on to the
//! allocator below.

use std::alloc::{GlobalAlloc, Layout};

use crate::{Sealable, asked};

// SAFETY: every method hands its arguments to `A` as they are, and gives back what `A`
// returns. Whatever comes before that neither allocates from here nor unwinds: it is a
// test of the thread's own variable, and at most a line of output before the end of the
// process.
unsafe impl<A: GlobalAlloc> GlobalAlloc for Sealable<A> {
  #[inline]
  unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
    asked(layout.size());
    // SAFETY: the caller's.
    unsafe { self.0.alloc(layout) }
  }

  #[inline]
  unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
    asked(layout.size());
    // SAFETY: the caller's.
    unsafe { self.0.alloc_zeroed(layout) }
  }

  #[inline]
  unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
    asked(size);
    // SAFETY: the caller's.
    unsafe { self.0.realloc(at, layout, size) }
  }

  #[inline]
  unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
    // SAFETY: the caller's.
    unsafe { self.0.dealloc(at, layout) }
  }
}
