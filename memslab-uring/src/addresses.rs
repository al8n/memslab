//! Where the kernel writes the address of a peer whose connection it accepts, and
//! reads that of one to connect to.
//!
//! Each operation has a field of its own, at the index of its slot.
//!
//! # The capsule
//!
//! The kernel uses a field from the moment its entry is submitted until the
//! entry's completion. So nobody makes a reference to a field, nor a unique one to
//! the table.

use core::{
  cell::UnsafeCell,
  net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
};

use crate::{
  error::OutOfMemory,
  table::{Held, reserve},
};

/// The length of the longest address that has a place here, which is one of IPv6.
const LONGEST: u32 = 28;

/// The length of an address of IPv4: 8 bytes, and 8 zeros behind them.
const IPV4_LEN: u32 = 16;

/// The families of the addresses, as the kernel numbers them.
const IPV4: u16 = 2;
const IPV6: u16 = 10;

/// One field: an address, and how long it is.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct Field {
  address: [u8; LONGEST as usize],
  len: u32,
}

/// The fields of all operations.
#[derive(Debug)]
pub(crate) struct Addresses(Held<UnsafeCell<Field>>);

impl Addresses {
  /// How many bytes the field of one operation takes.
  pub(crate) const FIELD: usize = size_of::<Field>();

  /// Fields for `len` operations.
  #[inline]
  pub(crate) fn new(len: u32) -> Result<Self, OutOfMemory> {
    let mut fields = reserve(len)?;
    for _ in 0..len {
      if fields.len() == fields.capacity() {
        break;
      }
      fields.push(UnsafeCell::new(Field {
        address: [0; LONGEST as usize],
        len: 0,
      }));
    }
    Ok(Self(Held::new(fields)))
  }

  /// Says whether the kernel may write to a field. If it may, a drop leaks them
  /// all.
  #[inline]
  pub(crate) const fn hold(&mut self, held: bool) {
    self.0.hold(held);
  }

  /// Makes the field at `index` ready for an entry. Returns where the kernel is
  /// to write the address, and where its length, which says first how much room
  /// there is.
  ///
  /// # Safety
  ///
  /// The kernel has no entry that names the field.
  #[inline]
  pub(crate) unsafe fn ready(&self, index: u32) -> Option<(*mut u8, *mut u32)> {
    let field = self.0.get(index as usize)?.get();
    // SAFETY: the length lies inside the field.
    let len = unsafe { &raw mut (*field).len };
    // SAFETY: the field is there, and nobody else touches it: the kernel does
    // not, by the caller's word.
    unsafe { len.write(LONGEST) };
    Some((field.cast(), len))
  }

  /// Writes `to` to the field at `index`, for an entry that is to read it.
  ///
  /// # Safety
  ///
  /// The kernel has no entry that names the field.
  #[inline]
  pub(crate) unsafe fn write(&self, index: u32, to: SocketAddr) {
    let Some(field) = self.0.get(index as usize) else {
      return;
    };
    // SAFETY: the field is there, and nobody else touches it: the kernel does not,
    // by the caller's word.
    unsafe { field.get().write(sockaddr(to)) };
  }

  /// Where the address lies that was written to the field at `index`, and how long
  /// it is.
  ///
  /// # Safety
  ///
  /// The kernel has no entry that names the field.
  #[inline]
  pub(crate) unsafe fn written(&self, index: u32) -> Option<(*const u8, u32)> {
    let field = self.0.get(index as usize)?.get();
    // SAFETY: the length lies inside the field.
    let len = unsafe { &raw const (*field).len };
    // SAFETY: the field is there, whole from the start, and nobody writes to it: the
    // kernel does not, by the caller's word.
    let len = unsafe { len.read() };
    Some((field.cast_const().cast(), len))
  }

  /// The address that the kernel has written to the field at `index`, if it is
  /// one of IPv4 or IPv6.
  ///
  /// # Safety
  ///
  /// The kernel has no entry that names the field. Its completion was read.
  #[inline]
  pub(crate) unsafe fn read(&self, index: u32) -> Option<SocketAddr> {
    let field = self.0.get(index as usize)?.get();
    // SAFETY: the field is there, whole from the start, and nobody else touches
    // it: the kernel does not, by the caller's word.
    let Field { address, len } = unsafe { field.read() };
    // The kernel says how long the address is, not how much of it there was
    // room for.
    parse(address.get(..len.min(LONGEST) as usize)?)
  }
}

/// `to`, as a `sockaddr` of its family.
#[inline]
fn sockaddr(to: SocketAddr) -> Field {
  let mut field = Field {
    address: [0; LONGEST as usize],
    len: 0,
  };
  let port = to.port().to_be_bytes();
  let mut write = |parts: [&[u8]; 5]| {
    for (place, byte) in field.address.iter_mut().zip(parts.into_iter().flatten()) {
      *place = *byte;
    }
  };
  match to {
    SocketAddr::V4(to) => {
      write([&IPV4.to_ne_bytes(), &port, &to.ip().octets(), &[], &[]]);
      field.len = IPV4_LEN;
    }
    SocketAddr::V6(to) => {
      write([
        &IPV6.to_ne_bytes(),
        &port,
        &to.flowinfo().to_ne_bytes(),
        &to.ip().octets(),
        &to.scope_id().to_ne_bytes(),
      ]);
      field.len = LONGEST;
    }
  }
  field
}

/// The address in `bytes`, which are a `sockaddr` of one family or another.
#[inline]
fn parse(bytes: &[u8]) -> Option<SocketAddr> {
  let family = u16::from_ne_bytes(*bytes.first_chunk()?);
  let port = u16::from_be_bytes(*bytes.get(2..)?.first_chunk()?);
  let rest = bytes.get(4..)?;
  match family {
    IPV4 => {
      let ip: [u8; 4] = *rest.first_chunk()?;
      Some(SocketAddrV4::new(Ipv4Addr::from(ip), port).into())
    }
    IPV6 => {
      let flow = u32::from_ne_bytes(*rest.first_chunk()?);
      let ip: [u8; 16] = *rest.get(4..)?.first_chunk()?;
      let scope = u32::from_ne_bytes(*rest.get(20..)?.first_chunk()?);
      Some(SocketAddrV6::new(Ipv6Addr::from(ip), port, flow, scope).into())
    }
    _ => None,
  }
}

#[cfg(test)]
mod tests;
