use super::*;

fn resolved(config: RingConfig, classes: usize) -> ResolvedRing {
  config.resolve(classes).unwrap()
}

#[test]
fn the_completion_queue_holds_everything_that_can_wait() {
  let config = RingConfig::new(20_096, 10_032).with_rx(1024);
  let ring = resolved(config, 1);
  assert_eq!(ring.waiting(), 20_096 + 64 + 1 + 1024);
  assert_eq!(ring.completions(), 32_768);
  assert_eq!(ring.submissions(), 256);
  assert_eq!((ring.ops(), ring.sockets()), (20_096, 10_032));
  // The buffers count for each size class.
  let ring = resolved(config.with_rx(4096), 4);
  assert_eq!(ring.waiting(), 20_096 + 65 + 4 * 4096);
  assert_eq!(ring.completions(), 65_536);
  // A pool without a class lends nothing.
  assert_eq!(resolved(config, 0).waiting(), 20_161);
}

#[test]
fn the_largest_ring_fits_exactly() {
  let ops = 65_536 - 65 - 256;
  let config = RingConfig::new(ops, 1);
  assert_eq!(resolved(config, 1).completions(), 65_536);
  let too_many = TooManyCompletions::new(65_537, 65_536);
  assert_eq!(
    RingConfig::new(ops + 1, 1).resolve(1),
    Err(RingConfigError::Completions(too_many))
  );
  assert_eq!((too_many.needed(), too_many.allowed()), (65_537, 65_536));
  let most = RingConfig::new(u32::MAX, 1).with_rx(32_768);
  assert!(matches!(
    most.resolve(usize::MAX),
    Err(RingConfigError::Completions(_))
  ));
}

#[test]
fn a_short_ring_has_short_queues() {
  let ring = resolved(RingConfig::new(5, 1).with_rx(1), 1);
  assert_eq!(ring.submissions(), 8);
  assert_eq!((ring.waiting(), ring.completions()), (71, 128));
  // The kernel wants no fewer completions than submissions.
  let ring = resolved(RingConfig::new(5, 1).with_rx(1).with_sq(1000), 1);
  assert_eq!((ring.submissions(), ring.completions()), (1024, 1024));
}

#[test]
fn a_number_out_of_range_is_named() {
  let config = RingConfig::new(8, 8);
  for (config, error) in [
    (RingConfig::new(0, 8), RingConfigError::NoOps),
    (RingConfig::new(8, 0), RingConfigError::NoSockets),
    (config.with_rx(0), RingConfigError::Rx(0)),
    (config.with_rx(48), RingConfigError::Rx(48)),
    (config.with_rx(65_536), RingConfigError::Rx(65_536)),
    (config.with_sq(0), RingConfigError::Sq(0)),
    (config.with_sq(32_769), RingConfigError::Sq(32_769)),
  ] {
    assert_eq!(config.resolve(1), Err(error));
  }
}

#[test]
fn the_getters_give_back_what_was_set() {
  let config = RingConfig::new(3, 4).with_rx(16).with_sq(2);
  assert_eq!((config.ops(), config.sockets(), config.rx()), (3, 4, 16));
  assert_eq!(resolved(config, 1).submissions(), 2);
}

#[test]
fn the_footprint_is_that_of_the_tables_and_the_queues() {
  let ring = resolved(RingConfig::new(1000, 500), 1);
  let tables = 1000 * size_of::<Op>() + 500 * size_of::<Place<OwnedFd>>();
  let queues = 64 * ring.submissions() as usize + 16 * ring.completions() as usize;
  assert_eq!(ring.footprint(), tables + queues);
}
