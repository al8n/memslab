use super::*;

/// The `sockaddr` of `address`, as the kernel writes it.
fn bytes_of(address: SocketAddr) -> Vec<u8> {
  let port = address.port().to_be_bytes();
  match address {
    SocketAddr::V4(address) => {
      let (family, ip) = (IPV4.to_ne_bytes(), address.ip().octets());
      let parts: [&[u8]; 4] = [&family, &port, &ip, &[0; 8]];
      parts.concat()
    }
    SocketAddr::V6(address) => {
      let (family, ip) = (IPV6.to_ne_bytes(), address.ip().octets());
      let flow = address.flowinfo().to_ne_bytes();
      let scope = address.scope_id().to_ne_bytes();
      let parts: [&[u8]; 5] = [&family, &port, &flow, &ip, &scope];
      parts.concat()
    }
  }
}

/// Does with the field at `index` what an accept does: writes as much of `bytes`
/// as there is room for, and then how many there were.
fn write(fields: &Addresses, index: u32, bytes: &[u8]) {
  // SAFETY: there is no kernel here.
  let (address, len) = unsafe { fields.ready(index) }.unwrap();
  // SAFETY: the field is there.
  let room = unsafe { len.read() } as usize;
  for (offset, byte) in bytes.iter().take(room).enumerate() {
    // SAFETY: the offset lies inside the room.
    let at = unsafe { address.add(offset) };
    // SAFETY: as above.
    unsafe { at.write(*byte) };
  }
  // SAFETY: the field is there.
  unsafe { len.write(bytes.len() as u32) };
}

fn read(fields: &Addresses, index: u32) -> Option<SocketAddr> {
  // SAFETY: there is no kernel here.
  unsafe { fields.read(index) }
}

/// Reads the field at `index` as a connect does.
fn written(fields: &Addresses, index: u32) -> Option<Vec<u8>> {
  // SAFETY: there is no kernel here.
  let (address, len) = unsafe { fields.written(index) }?;
  let bytes = (0..len as usize).map(|offset| {
    // SAFETY: the offset lies inside the address.
    let at = unsafe { address.add(offset) };
    // SAFETY: as above, and the field is whole from the start.
    unsafe { at.read() }
  });
  Some(bytes.collect())
}

#[test]
fn an_address_comes_back_as_it_was() {
  let mut fields = Addresses::new(3).unwrap();
  // As in a ring, which lets it go at its end.
  fields.hold(true);
  let addresses: [SocketAddr; 3] = [
    "192.0.2.7:65535".parse().unwrap(),
    "[2001:db8::7]:443".parse().unwrap(),
    SocketAddrV6::new(Ipv6Addr::LOCALHOST, 1, 0x0A0B_0C0D, 7).into(),
  ];
  for address in addresses {
    write(&fields, 1, &bytes_of(address));
    assert_eq!(read(&fields, 1), Some(address));
  }
  // Nobody has written to its neighbours.
  assert_eq!((read(&fields, 0), read(&fields, 2)), (None, None));
  fields.hold(false);
}

#[test]
fn an_address_goes_out_as_the_kernel_writes_it() {
  let fields = Addresses::new(2).unwrap();
  let addresses: [SocketAddr; 3] = [
    "[2001:db8::7]:443".parse().unwrap(),
    // Nothing is left of the one before it, which is longer.
    "192.0.2.7:65535".parse().unwrap(),
    SocketAddrV6::new(Ipv6Addr::LOCALHOST, 1, 0x0A0B_0C0D, 7).into(),
  ];
  for address in addresses {
    // SAFETY: there is no kernel here.
    unsafe { fields.write(0, address) };
    assert_eq!(written(&fields, 0), Some(bytes_of(address)));
    assert_eq!(read(&fields, 0), Some(address));
  }
  assert_eq!(written(&fields, 1), Some(Vec::new()));
}

/// The kernel gives the whole length, also of an address that did not fit.
#[test]
fn an_address_that_is_too_long_stays_in_its_field() {
  let fields = Addresses::new(2).unwrap();
  let address: SocketAddr = "198.51.100.1:80".parse().unwrap();
  write(&fields, 1, &bytes_of(address));
  // The longest one of a Unix socket.
  let mut unix = vec![b'x'; 110];
  unix[..2].copy_from_slice(&1_u16.to_ne_bytes());
  write(&fields, 0, &unix);
  assert_eq!(read(&fields, 0), None);
  assert_eq!(read(&fields, 1), Some(address));
}

#[test]
fn a_part_of_an_address_is_none() {
  let address: SocketAddr = "192.0.2.7:80".parse().unwrap();
  let whole = bytes_of(address);
  for len in 0..8 {
    assert_eq!(parse(&whole[..len]), None);
  }
  assert_eq!(parse(&whole[..8]), Some(address));
  let whole = bytes_of("[2001:db8::7]:443".parse().unwrap());
  assert_eq!(whole.len(), LONGEST as usize);
  for len in 0..whole.len() {
    assert_eq!(parse(&whole[..len]), None);
  }
}

#[test]
fn a_field_that_is_not_there_is_none() {
  let fields = Addresses::new(1).unwrap();
  // SAFETY: there is no kernel here.
  assert!(unsafe { fields.ready(1) }.is_none());
  // SAFETY: as above.
  unsafe { fields.write(1, "192.0.2.7:80".parse().unwrap()) };
  assert_eq!((read(&fields, 1), written(&fields, 1)), (None, None));
  assert_eq!(written(&fields, 0), Some(Vec::new()));
}
