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
