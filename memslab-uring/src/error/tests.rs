use super::*;

#[test]
fn every_error_says_what_is_wrong() {
  let refused = SystemRefused::new(Step::Map, Errno::NOMEM);
  assert_eq!(refused.step(), Step::Map);
  assert_eq!(refused.error(), OsError::new(Errno::NOMEM));
  let cases = [
    (SetupError::Unsupported, "this kernel has no io_uring"),
    (SetupError::Forbidden, "this process may not use io_uring"),
    (
      SetupError::TooOld,
      "io_uring is older than that of Linux 6.1",
    ),
    (
      SetupError::Missing(Need::TimedWait),
      "the kernel's io_uring lacks a wait with a time limit",
    ),
    (
      SetupError::Layout,
      "the kernel describes its queues in a way that this crate does not understand",
    ),
  ];
  for (error, text) in cases {
    assert_eq!(error.to_string(), text);
  }
  let text = SetupError::System(refused).to_string();
  assert!(text.starts_with("the system refused to map the ring's queues: "));
}

/// The standard library knows the number too.
#[test]
fn an_error_of_the_system_is_one_of_the_library() {
  let reset = OsError::new(Errno::CONNRESET);
  assert_eq!(reset.raw_os_error(), Errno::CONNRESET.raw_os_error());
  assert_eq!(reset.kind(), io::ErrorKind::ConnectionReset);
  assert_eq!(reset.to_string(), io::Error::from(reset).to_string());
  let library = io::Error::from(reset);
  assert_eq!(library.raw_os_error(), Some(reset.raw_os_error()));
  // What the caller of a turn is told to look for.
  let kinds = [Errno::AGAIN, Errno::NOMEM].map(|errno| OsError::new(errno).kind());
  let expected = [io::ErrorKind::WouldBlock, io::ErrorKind::OutOfMemory];
  assert_eq!(kinds, expected);
}

#[test]
fn needs_and_steps_have_names_of_their_own() {
  let needs = [
    Need::OneMapping,
    Need::KeptCompletions,
    Need::TimedWait,
    Need::Poll,
    Need::Cancel,
    Need::Receive,
    Need::Accept,
    Need::Send,
    Need::Connect,
  ]
  .map(|need| need.to_string());
  let steps = [
    Step::Create,
    Step::Map,
    Step::Probe,
    Step::LimitWorkers,
    Step::RegisterBuffers,
    Step::Waker,
  ]
  .map(|step| step.to_string());
  let mut names = [needs.as_slice(), steps.as_slice()].concat();
  let count = names.len();
  names.sort_unstable();
  names.dedup();
  assert_eq!(names.len(), count);
}

#[test]
fn config_submit_shutdown_and_turn_errors_format_and_expose_payloads() {
  let too_many = TooManyCompletions::new(70_000, 65_536);
  assert_eq!((too_many.needed(), too_many.allowed()), (70_000, 65_536));
  assert_eq!(
    too_many.to_string(),
    "70000 completions could wait at once, and the kernel's queue holds 65536"
  );

  let oom = OutOfMemory::new(4096);
  assert_eq!(oom.bytes(), 4096);
  assert_eq!(
    SetupError::Memory(oom).to_string(),
    "the allocator refused 4096 bytes"
  );

  let limit = DescriptorLimit::new(512, 256);
  assert_eq!((limit.needed(), limit.allowed()), (512, 256));
  assert_eq!(
    SetupError::Descriptors(limit).to_string(),
    "512 sockets, and RLIMIT_NOFILE allows this process 256 descriptors in all"
  );

  for (error, expected) in [
    (
      RingConfigError::NoOps,
      "a ring needs at least one operation",
    ),
    (
      RingConfigError::NoSockets,
      "a ring needs at least one socket",
    ),
    (
      RingConfigError::TooManySockets(200_000),
      "200000 sockets: more than 131072",
    ),
    (
      RingConfigError::Rx(3),
      "3 receive buffers for each size class: not a power of two up to 32768",
    ),
    (
      RingConfigError::Sq(0),
      "a submission queue of 0: not between 1 and 32768",
    ),
    (
      RingConfigError::Completions(too_many),
      "70000 completions could wait at once, and the kernel's queue holds 65536",
    ),
  ] {
    assert_eq!(error.to_string(), expected);
    assert_eq!(SetupError::Config(error).to_string(), expected);
  }

  for (error, expected) in [
    (SubmitError::Full, "the ring is full"),
    (
      SubmitError::UnknownSocket,
      "not an open socket of this ring",
    ),
    (
      SubmitError::UnknownClass,
      "not a size class of this ring's receive pool",
    ),
    (SubmitError::RecvInFlight, "the socket receives already"),
    (SubmitError::SendInFlight, "the socket sends already"),
  ] {
    assert_eq!(error.to_string(), expected);
  }

  assert_eq!(UnknownSocket.to_string(), "not an open socket of this ring");
  assert_eq!(
    ShutdownError::UnknownSocket.to_string(),
    "not an open socket of this ring"
  );
  assert!(
    ShutdownError::Refused(OsError::new(Errno::NOTCONN))
      .to_string()
      .starts_with("the system refused to shut the socket down: ")
  );
  assert_eq!(
    TurnError::Lost.to_string(),
    "nobody knows any more what the kernel has"
  );
  assert!(
    TurnError::Refused(OsError::new(Errno::AGAIN))
      .to_string()
      .starts_with("the kernel refused to go on: ")
  );
}
