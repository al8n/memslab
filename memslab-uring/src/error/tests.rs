use super::*;

#[test]
fn every_error_says_what_is_wrong() {
  let refused = SystemRefused::new(Step::Map, Errno::NOMEM);
  assert_eq!(refused.step(), Step::Map);
  assert_eq!(refused.errno(), Errno::NOMEM);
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

#[test]
fn needs_and_steps_have_names_of_their_own() {
  let needs = [
    Need::OneMapping,
    Need::KeptCompletions,
    Need::TimedWait,
    Need::Poll,
    Need::Cancel,
  ]
  .map(|need| need.to_string());
  let steps = [
    Step::Create,
    Step::Map,
    Step::Probe,
    Step::LimitWorkers,
    Step::ReadAffinity,
    Step::PinWorkers,
  ]
  .map(|step| step.to_string());
  let mut names = [needs.as_slice(), steps.as_slice()].concat();
  let count = names.len();
  names.sort_unstable();
  names.dedup();
  assert_eq!(names.len(), count);
}
