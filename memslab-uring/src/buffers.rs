//! A ring of buffers: the memory in which the ring tells the kernel where it
//! may put what arrives.
//!
//! An entry holds the address of a buffer, its length, and a number. The ring
//! writes entries, and moves the tail. The kernel takes them one after another,
//! each when there is something to put into it, and names the number in a
//! completion.
//!
//! # The capsule
//!
//! This module reaches the shared memory through raw pointers and one atomic,
//! and never makes a reference to an entry. The kernel only reads it: an entry
//! after the tail that covers it, and not any more once a completion has named
//! its number. So the ring can write over an entry that lay there a lap before.

use core::{
  alloc::Layout,
  mem::{offset_of, size_of},
  ptr::NonNull,
  sync::atomic::AtomicU16,
};
use std::alloc::{alloc_zeroed, dealloc};

use rustix::io_uring::{io_uring_buf, io_uring_buf_reg, io_uring_ptr};

use crate::{error::OutOfMemory, queue::PUBLISH};

/// An entry but for its last two bytes. In the first entry of a ring the tail
/// lies there, so nobody writes them with an entry.
#[derive(Clone, Copy)]
#[repr(C, packed)]
struct Entry {
  at: io_uring_ptr,
  len: u32,
  number: u16,
}

// The kernel reads the entries, so their layout is the kernel's.
const _: () = {
  assert!(offset_of!(Entry, at) == offset_of!(io_uring_buf, addr));
  assert!(offset_of!(Entry, len) == offset_of!(io_uring_buf, len));
  assert!(offset_of!(Entry, number) == offset_of!(io_uring_buf, bid));
  assert!(size_of::<Entry>() == offset_of!(io_uring_buf, resv));
  assert!(size_of::<io_uring_buf>() == 16);
};

/// One ring of buffers, and its memory.
///
/// The kernel may read the memory for as long as it has a receive that takes
/// buffers from here. Dropping this frees it, so whoever has it keeps it until
/// then.
#[derive(Debug)]
pub(crate) struct BufferRing {
  entries: NonNull<io_uring_buf>,
  layout: Layout,
  /// One less than the number of entries, which is a power of two.
  mask: u16,
  /// How many entries were written so far. It wraps.
  tail: u16,
}

impl BufferRing {
  /// Memory for `len` entries: a power of two up to 32,768.
  ///
  /// It is made of whole pages, of `page` bytes each, because the kernel holds
  /// on to whole pages.
  #[inline]
  pub(crate) fn new(len: u32, page: usize) -> Result<Self, OutOfMemory> {
    let bytes = (len as usize).saturating_mul(size_of::<io_uring_buf>());
    let refused = OutOfMemory::new(bytes);
    let layout = bytes
      .checked_next_multiple_of(page)
      .and_then(|bytes| Layout::from_size_align(bytes, page).ok())
      .filter(|layout| layout.size() > 0)
      .ok_or(refused)?;
    // SAFETY: the layout is not empty.
    let at = unsafe { alloc_zeroed(layout) };
    Ok(Self {
      entries: NonNull::new(at.cast()).ok_or(refused)?,
      layout,
      mask: len.wrapping_sub(1) as u16,
      tail: 0,
    })
  }

  /// What the kernel has to be told about this ring, which is to be the one of
  /// `group`.
  #[inline]
  pub(crate) fn registration(&self, group: u16) -> io_uring_buf_reg {
    let mut registration = io_uring_buf_reg::default();
    registration.ring_addr = io_uring_ptr::new(self.entries.as_ptr().cast());
    registration.ring_entries = u32::from(self.mask).saturating_add(1);
    registration.bgid = group;
    registration
  }

  /// Lends the kernel the `len` bytes at `at`, as the buffer with this
  /// `number`.
  ///
  /// # Safety
  ///
  /// The memory is valid, and nobody but the kernel touches it, until a
  /// completion that names `number` was read, or until no receive that takes
  /// buffers from here is left.
  ///
  /// The kernel has fewer buffers of this ring than the ring has entries. One
  /// that a completion has named, and that was read, is not among them.
  #[inline]
  pub(crate) unsafe fn lend(&mut self, at: *mut u8, len: u32, number: u16) {
    let entry = Entry {
      at: io_uring_ptr::new(at.cast()),
      len,
      number,
    };
    // SAFETY: the index is at most the mask, so the entry lies in the memory.
    let place = unsafe { self.entries.add(usize::from(self.tail & self.mask)) };
    // SAFETY: the place is inside the memory. The kernel takes the entries in
    // turn, and has fewer than there are, so it is done with this one, which lay
    // there a lap before. The tail behind the first entry is not written.
    unsafe { place.cast::<Entry>().write(entry) };
    self.tail = self.tail.wrapping_add(1);
    self.shared_tail().store(self.tail, PUBLISH);
  }

  /// The tail that both sides see.
  #[inline]
  fn shared_tail(&self) -> &AtomicU16 {
    // SAFETY: the tail lies inside the first entry.
    let at = unsafe {
      self
        .entries
        .cast::<u8>()
        .add(offset_of!(io_uring_buf, resv))
    };
    // SAFETY: the two bytes are aligned, and are there for as long as `self` is.
    // From the registration on, both sides access them as an atomic alone.
    unsafe { AtomicU16::from_ptr(at.as_ptr().cast()) }
  }
}

impl Drop for BufferRing {
  #[inline]
  fn drop(&mut self) {
    // SAFETY: the memory was allocated with this layout, and is freed once. The
    // kernel has no receive left that would read it.
    unsafe { dealloc(self.entries.as_ptr().cast(), self.layout) };
  }
}

#[cfg(test)]
mod tests;
