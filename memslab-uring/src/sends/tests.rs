use memslab::{ClassSpec, LocalSlabPool, PoolConfig};

use super::*;

/// What the next entry of the send at 0 would offer: how far behind `start` it
/// begins, and how many bytes that are.
fn rest(sends: &Sends, start: *const u8) -> Option<(usize, u32)> {
  let (from, len) = sends.rest(0)?;
  Some((from.addr() - start.addr(), len))
}

fn lease(bytes: &[u8]) -> SlabLease {
  let config = PoolConfig::new().with_classes(&[ClassSpec::at_least(1, 1)]);
  let pool = LocalSlabPool::new(config).unwrap();
  let (class, _) = pool.classes().next().unwrap();
  let mut lease = pool.checkout_slot(class).unwrap();
  lease.extend_from_slice(bytes).unwrap();
  lease
}

#[test]
fn a_send_goes_on_where_the_kernel_has_stopped() {
  let mut consumed = lease(b"xx0123456789");
  consumed.consume(2).unwrap();
  let shared = lease(b"0123456789").into_shared().unwrap();
  let received = RxBuf::new(lease(b"0123456789"), 0);
  let vec = b"0123456789".to_vec();
  for bytes in [
    consumed.into(),
    shared.into(),
    received.into(),
    TxBuf::from(vec),
  ] {
    assert_eq!(bytes.data(), b"0123456789");
    // The bytes stay where they are when their owner moves.
    let start = bytes.data().as_ptr();
    let mut sends = Sends::new(1).unwrap();
    assert_eq!(rest(&sends, start), None);
    sends.keep(0, bytes);
    assert_eq!(rest(&sends, start), Some((0, 10)));
    assert_eq!(sends.took(0, 3), Progress::More);
    assert_eq!(sends.took(0, 0), Progress::More);
    assert_eq!(rest(&sends, start), Some((3, 7)));
    assert_eq!(sends.took(0, 7), Progress::Done);
    let (bytes, sent) = sends.take(0).unwrap();
    assert_eq!((bytes.data(), sent), (&b"0123456789"[..], 10));
    assert!(sends.take(0).is_none() && sends.rest(0).is_none());
  }
}

/// The kernel cannot have taken more than there was. That changes nothing.
#[test]
fn more_than_there_is_was_not_sent() {
  let mut sends = Sends::new(1).unwrap();
  let bytes = vec![7; 4];
  let start = bytes.as_ptr();
  sends.keep(0, bytes.into());
  assert_eq!(sends.took(0, 1), Progress::More);
  assert_eq!(sends.took(0, 4), Progress::Impossible);
  assert_eq!(sends.took(0, u32::MAX), Progress::Impossible);
  assert_eq!(rest(&sends, start), Some((1, 3)));
  assert_eq!(sends.take(0).unwrap().1, 1);
  // The next send starts from its beginning.
  let bytes = vec![8; 2];
  let start = bytes.as_ptr();
  sends.keep(0, bytes.into());
  assert_eq!(rest(&sends, start), Some((0, 2)));
}

#[test]
fn nothing_can_be_sent_too() {
  let mut sends = Sends::new(1).unwrap();
  sends.keep(0, Vec::new().into());
  assert_eq!(sends.rest(0).unwrap().1, 0);
  assert_eq!(sends.took(0, 0), Progress::Done);
  // A place that is not there has nothing.
  sends.keep(1, vec![1].into());
  assert!(sends.rest(1).is_none() && sends.take(1).is_none());
  assert_eq!(sends.took(1, 1), Progress::Impossible);
}
