use memslab::{ClassSpec, LocalSlabPool, PoolConfig};
use proptest::prelude::*;

use super::*;
use crate::{
  config::RingConfig,
  error::RingConfigError,
  kernel::sim::{Call, Release, Sim, SimFd},
};

proptest! {
  #![proptest_config(ProptestConfig {
    cases: if cfg!(miri) { 12 } else { 2000 },
    failure_persistence: None,
    ..ProptestConfig::default()
  })]

  #[test]
  fn a_ring_does_what_its_model_expects(
    bytes in proptest::collection::vec(any::<u8>(), 0..if cfg!(miri) { 120 } else { 600 }),
  ) {
    model::run(&bytes);
  }
}

fn sizes(ops: u32, sockets: u32, sq: u32) -> ResolvedRing {
  let config = RingConfig::new(ops, sockets).with_rx(1).with_sq(sq);
  config.resolve(0).unwrap()
}

/// A ring over a kernel that does not let a descriptor close too early.
fn ring(ops: u32) -> (Sim, Driver<Sim>) {
  let sim = Sim::new(Release::V6_18);
  sim.rule(|rules| rules.no_early_close = true);
  let ring = Driver::new(sim.clone(), &sizes(ops, 4, 8)).unwrap();
  (sim, ring)
}

/// A pool with one size class, of 4 slots.
fn pool() -> LocalSlabPool {
  let config = PoolConfig::new().with_classes(&[ClassSpec::at_least(1, 4)]);
  LocalSlabPool::new(config).unwrap()
}

const ONCE: Work = Work::Poll {
  events: PollFlags::IN,
  standing: false,
};
const STANDING: Work = Work::Poll {
  events: PollFlags::IN,
  standing: true,
};

fn adopt(sim: &Sim, ring: &mut Driver<Sim>) -> (Key, SimFd) {
  let (near, far) = sim.stream();
  (ring.adopt(near).unwrap(), far)
}

fn start(ring: &mut Driver<Sim>, work: Work, socket: Option<Key>, token: u64) -> Key {
  ring.start(work, socket, token, None).unwrap()
}

fn turn(ring: &mut Driver<Sim>) {
  ring.turn(Wait::now()).unwrap();
}

/// What happened, in short: `token=result` for an operation, and a sign for the
/// rest.
fn events(ring: &mut Driver<Sim>) -> Vec<String> {
  let mut events = Vec::new();
  while let Some(happened) = ring.next() {
    events.push(match happened {
      Happened::Went { token, result, .. } => format!("{token}+{result}"),
      Happened::Ended { token, result, .. } => match result {
        Ok(result) => format!("{token}={result}"),
        Err(Errno::CANCELED) => format!("{token}=cancelled"),
        Err(errno) => format!("{token}={errno}"),
      },
      Happened::Closed { token } => format!("closed {token}"),
      Happened::Woken => "woken".to_owned(),
    });
  }
  events
}

const NOTHING: [&str; 0] = [];

#[test]
fn an_operation_ends_once_and_frees_its_slot() {
  let (sim, mut ring) = ring(2);
  let first = start(&mut ring, Work::Nop, None, 1);
  start(&mut ring, Work::Nop, None, 2);
  let full = ring.start(Work::Nop, None, 3, None).unwrap_err();
  assert_eq!(full.0, SubmitError::Full);
  assert_eq!(sim.taken(), 0);
  turn(&mut ring);
  // Its last event was not read, so the slot is still taken.
  assert!(ring.start(Work::Nop, None, 3, None).is_err());
  assert_eq!(events(&mut ring), ["1=0", "2=0"]);
  assert!(!ring.cancel(first));
  start(&mut ring, Work::Nop, None, 3);
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["3=0"]);
}

#[test]
fn what_is_cancelled_before_the_turn_never_reaches_the_kernel() {
  let (sim, mut ring) = ring(4);
  turn(&mut ring);
  let taken = sim.taken();
  let op = start(&mut ring, Work::Nop, None, 1);
  assert!(ring.cancel(op));
  assert!(ring.cancel(op), "its event was not read yet");
  // The turn does not wait: there is an event that no completion brings.
  ring.turn(Wait::forever()).unwrap();
  assert_eq!(sim.taken(), taken);
  assert_eq!(events(&mut ring), ["1=cancelled"]);
  assert!(!ring.cancel(op));
}

#[test]
fn a_cancel_in_the_kernel_ends_with_the_operations_own_completion() {
  let (sim, mut ring) = ring(4);
  let (socket, _far) = adopt(&sim, &mut ring);
  let op = start(&mut ring, ONCE, Some(socket), 1);
  turn(&mut ring);
  assert_eq!(events(&mut ring), NOTHING);
  assert!(ring.cancel(op));
  assert_eq!(events(&mut ring), NOTHING);
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["1=cancelled"]);
  assert_eq!(ring.in_kernel(), 1, "only the ring's own poll");
}

/// The kernel is about to try the read again on its own when the cancel comes, so
/// the cancel finds nothing. The read then waits as before, and only another
/// cancel ends it.
#[test]
fn a_cancel_that_missed_is_sent_again() {
  let (sim, mut ring) = ring(4);
  let pool = pool();
  let (class, _) = pool.classes().next().unwrap();
  let (socket, _far) = adopt(&sim, &mut ring);
  let lease = pool.checkout_slot(class);
  let read = ring.start(Work::Read, Some(socket), 1, lease).unwrap();
  // The call takes every entry, and something comes after the read's first try.
  sim.choose([0, 1]);
  sim.rule(|rules| rules.no_deferred_work = true);
  turn(&mut ring);
  assert!(ring.cancel(read));
  turn(&mut ring);
  assert_eq!(events(&mut ring), NOTHING);
  // Now the read is tried again, but only after the second cancel has looked.
  sim.rule(|rules| rules.no_deferred_work = false);
  turn(&mut ring);
  assert_eq!(events(&mut ring), NOTHING);
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["1=cancelled"]);
  assert_eq!((ring.strays(), ring.in_kernel()), (0, 1));
}

#[test]
fn a_standing_operation_goes_on_until_it_is_cancelled() {
  let (sim, mut ring) = ring(4);
  let (socket, far) = adopt(&sim, &mut ring);
  let op = start(&mut ring, STANDING, Some(socket), 1);
  turn(&mut ring);
  for _ in 0..3 {
    sim.send(&far, b"x");
    turn(&mut ring);
    assert_eq!(events(&mut ring), ["1+1"]);
  }
  turn(&mut ring);
  // This completion is not read yet when the cancel comes. The cancel finds
  // nothing, and the operation does not go on.
  assert!(ring.cancel(op));
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["1=1"]);
  turn(&mut ring);
  assert_eq!(events(&mut ring), NOTHING);
  assert_eq!(ring.in_kernel(), 1);
}

#[test]
fn a_close_comes_after_everything_on_the_socket() {
  let (sim, mut ring) = ring(8);
  let (socket, far) = adopt(&sim, &mut ring);
  start(&mut ring, ONCE, Some(socket), 1);
  start(&mut ring, STANDING, Some(socket), 2);
  turn(&mut ring);
  start(&mut ring, ONCE, Some(socket), 3);
  assert!(ring.close(socket, 9));
  // Two of them are still in the kernel.
  assert!(!sim.at_end(&far));
  assert!(ring.descriptor(socket).is_none());
  assert!(!ring.close(socket, 10));
  let refused = ring.start(ONCE, Some(socket), 4, None).unwrap_err();
  assert_eq!(refused.0, SubmitError::UnknownSocket);
  assert_eq!(events(&mut ring), ["3=cancelled"]);
  turn(&mut ring);
  assert!(!sim.at_end(&far));
  assert_eq!(
    events(&mut ring),
    ["1=cancelled", "2=cancelled", "closed 9"]
  );
  assert!(sim.at_end(&far));
}

#[test]
fn an_idle_socket_closes_at_once() {
  let (sim, mut ring) = ring(1);
  let (socket, far) = adopt(&sim, &mut ring);
  let (queued, other) = adopt(&sim, &mut ring);
  start(&mut ring, ONCE, Some(queued), 1);
  assert!(ring.close(socket, 5));
  assert!(ring.close(queued, 6));
  assert!(sim.at_end(&far) && sim.at_end(&other));
  ring.turn(Wait::forever()).unwrap();
  assert_eq!(events(&mut ring), ["1=cancelled", "closed 5", "closed 6"]);
}

/// A completion that was not read yet when the socket is closed: the operation
/// must not go on, or the close would wait for it for ever.
#[test]
fn a_close_ends_an_operation_that_was_about_to_go_on() {
  let (sim, mut ring) = ring(4);
  let (socket, far) = adopt(&sim, &mut ring);
  start(&mut ring, STANDING, Some(socket), 1);
  turn(&mut ring);
  sim.send(&far, b"x");
  turn(&mut ring);
  assert!(ring.close(socket, 2));
  assert_eq!(events(&mut ring), ["1=1", "closed 2"]);
  assert!(sim.at_end(&far));
}

#[test]
fn every_place_can_be_used_again() {
  let (sim, mut ring) = ring(4);
  let mut old = Vec::new();
  for round in 0..3 {
    let sockets = [(); 4].map(|()| adopt(&sim, &mut ring));
    let (near, _far) = sim.stream();
    assert!(ring.adopt(near).is_err());
    for (socket, _) in &sockets {
      start(&mut ring, ONCE, Some(*socket), round);
    }
    turn(&mut ring);
    for (socket, _) in &sockets {
      assert!(ring.close(*socket, round));
      old.push(*socket);
    }
    turn(&mut ring);
    assert_eq!(events(&mut ring).len(), 8);
  }
  assert!(old.iter().all(|&socket| !ring.close(socket, 0)));
}

#[test]
fn a_wake_ends_a_wait_and_is_reported_once() {
  let (sim, mut ring) = ring(1);
  let counter = Arc::clone(ring.counter());
  sim.signal_soon(&counter);
  ring.turn(Wait::forever()).unwrap();
  assert_eq!(events(&mut ring), ["woken"]);
  // Before the ring waits, and several times.
  sim.signal(&counter);
  sim.signal(&counter);
  ring.turn(Wait::forever()).unwrap();
  assert_eq!(events(&mut ring), ["woken"]);
  ring.turn(Wait::up_to(Duration::from_secs(1))).unwrap();
  assert_eq!(events(&mut ring), NOTHING);
}

/// A wake is one completion, so it does not end a wait for two before its time.
#[test]
fn a_batch_ends_with_its_count_or_with_its_time() {
  let (sim, mut ring) = ring(2);
  let within = Duration::from_millis(5);
  let counter = Arc::clone(ring.counter());
  sim.signal_soon(&counter);
  ring.turn(Wait::batch(2, within)).unwrap();
  assert_eq!(sim.now(), 5_000_000);
  assert_eq!(events(&mut ring), ["woken"]);
  for token in 0..2 {
    start(&mut ring, Work::Nop, None, token);
  }
  ring.turn(Wait::batch(2, within)).unwrap();
  assert_eq!(sim.now(), 5_000_000);
  assert_eq!(events(&mut ring), ["0=0", "1=0"]);
}

/// Somebody leaves more work, and wakes the ring again, after the ring was told
/// of the first wake and before it waits again.
#[test]
fn a_wake_between_two_turns_is_not_lost() {
  let (sim, mut ring) = ring(1);
  let counter = Arc::clone(ring.counter());
  sim.signal(&counter);
  ring.turn(Wait::forever()).unwrap();
  assert!(matches!(ring.next(), Some(Happened::Woken)));
  sim.signal(&counter);
  assert_eq!(events(&mut ring), NOTHING);
  ring.turn(Wait::forever()).unwrap();
  assert_eq!(events(&mut ring), ["woken"]);
}

#[test]
fn a_turn_makes_one_call_and_one_for_each_full_queue() {
  let sim = Sim::new(Release::V6_18);
  let mut ring = Driver::new(sim.clone(), &sizes(40, 1, 8)).unwrap();
  let calls = |sim: &Sim| sim.calls(Call::Enter);
  turn(&mut ring);
  assert_eq!(calls(&sim), 1);
  // Nothing to hand over, nothing to collect, and no time to wait.
  for wait in [
    Wait::now(),
    Wait::up_to(Duration::ZERO),
    Wait::batch(9, Duration::ZERO),
    Wait::batch(0, Duration::MAX),
  ] {
    ring.turn(wait).unwrap();
  }
  assert_eq!(calls(&sim), 1);
  for (count, more) in [(1, 1), (8, 1), (9, 2), (32, 4), (33, 5)] {
    let before = calls(&sim);
    for token in 0..count {
      start(&mut ring, Work::Nop, None, token);
    }
    turn(&mut ring);
    assert_eq!(calls(&sim) - before, more, "{count} operations");
    // What waits to be read is enough for a wait.
    ring.turn(Wait::forever()).unwrap();
    assert_eq!(calls(&sim) - before, more);
    assert_eq!(events(&mut ring).len(), count as usize);
  }
  // Something is deferred, and the flag says so.
  let counter = Arc::clone(ring.counter());
  sim.signal(&counter);
  let before = calls(&sim);
  turn(&mut ring);
  assert_eq!(calls(&sim) - before, 1);
  assert_eq!(events(&mut ring), ["woken"]);
}

#[test]
fn more_cancels_than_slots_wait_for_the_next_turn() {
  let sim = Sim::new(Release::V6_1);
  let mut ring = Driver::new(sim.clone(), &sizes(200, 1, 256)).unwrap();
  let (socket, _far) = adopt(&sim, &mut ring);
  let ops: Vec<Key> = (0..200)
    .map(|token| start(&mut ring, ONCE, Some(socket), token))
    .collect();
  turn(&mut ring);
  for op in ops {
    assert!(ring.cancel(op));
  }
  let mut ended = Vec::new();
  for _ in 0..4 {
    turn(&mut ring);
    ended.push(events(&mut ring).len());
  }
  assert_eq!(ended, [64, 64, 64, 8]);
}

/// The kernel has no memory for a request, and stops on the way, or at once.
#[test]
fn entries_that_the_kernel_did_not_take_stay_in_the_queue() {
  let (sim, mut ring) = ring(8);
  for token in 0..6 {
    start(&mut ring, Work::Nop, None, token);
  }
  // It takes 3 of the 7 entries, then none, and then the rest.
  sim.choose([1, 3, 0, 1, 0]);
  let refused = ring.turn(Wait::forever()).unwrap_err();
  assert_eq!(refused, TurnError::Refused(Errno::AGAIN));
  assert_eq!(events(&mut ring), ["0=0", "1=0"]);
  assert_eq!(ring.in_kernel(), 5);
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["2=0", "3=0", "4=0", "5=0"]);
}

#[test]
fn a_refused_call_is_an_error_and_an_interrupted_one_is_not() {
  let (sim, mut ring) = ring(2);
  start(&mut ring, Work::Nop, None, 1);
  sim.refuse(Call::Enter, 1, Errno::NOMEM);
  let refused = ring.turn(Wait::now()).unwrap_err();
  assert_eq!(refused, TurnError::Refused(Errno::NOMEM));
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["1=0"]);
  sim.refuse(Call::Enter, 3, Errno::INTR);
  ring.turn(Wait::forever()).unwrap();
  assert_eq!(events(&mut ring), NOTHING);
}

/// The kernel has no memory for a request, twice. The cancel stays in the queue,
/// and is offered again after a wait.
#[test]
fn a_finish_outlasts_a_lack_of_memory() {
  let (sim, mut ring) = ring(2);
  turn(&mut ring);
  let (before, calls) = (sim.now(), sim.calls(Call::Enter));
  // A refused round makes three calls: it submits, collects what is finished,
  // and waits.
  for round in 0..2 {
    sim.refuse(Call::Enter, calls + 3 * round + 1, Errno::AGAIN);
  }
  assert_eq!(ring.finish(Duration::from_secs(1)), 0);
  assert_eq!(sim.now() - before, 2 * SLICE);
}

/// The memory does not come back. The time runs out, and the ring can still be
/// finished later.
#[test]
fn a_finish_that_is_always_refused_ends_with_its_time() {
  let (sim, mut ring) = ring(2);
  turn(&mut ring);
  let (before, calls) = (sim.now(), sim.calls(Call::Enter));
  for round in 0..5 {
    sim.refuse(Call::Enter, calls + 3 * round + 1, Errno::AGAIN);
  }
  assert_ne!(ring.finish(Duration::from_nanos(5 * SLICE)), 0);
  assert_eq!(sim.now() - before, 5 * SLICE);
  assert_eq!(ring.finish(Duration::from_secs(1)), 0);
}

/// No Linux reports such a number, and it is no reason to panic.
#[test]
fn a_number_below_every_error_is_an_input_output_error() {
  let (sim, mut ring) = ring(2);
  let (socket, _far) = adopt(&sim, &mut ring);
  for (token, number) in [(1, -4096), (2, i32::MIN)] {
    let op = start(&mut ring, ONCE, Some(socket), token);
    turn(&mut ring);
    sim.forge(Completion::new(op.pack(), number, IoringCqeFlags::empty()));
    let expected = format!("{token}={}", Errno::IO);
    assert_eq!(events(&mut ring), [expected]);
  }
}

/// A completion that is not an operation's last one does not free its slot, and
/// one for nobody is counted.
#[test]
fn a_completion_that_names_nobody_is_ignored() {
  let (sim, mut ring) = ring(2);
  let (socket, _far) = adopt(&sim, &mut ring);
  let op = start(&mut ring, ONCE, Some(socket), 1);
  let queued = start(&mut ring, Work::Nop, None, 2);
  assert!(ring.cancel(queued));
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["2=cancelled"]);
  let more = IoringCqeFlags::MORE;
  let none = IoringCqeFlags::empty();
  sim.forge(Completion::new(op.pack(), 5, more));
  assert_eq!(events(&mut ring), NOTHING);
  assert_eq!(ring.strays(), 0);
  let bell = 2 + CANCELS;
  let numbers = [
    // A slot that is free, and one whose tenant is an older one.
    queued.pack(),
    Key {
      generation: 9,
      ..op
    }
    .pack(),
    // A cancel that was never sent, the ring's own poll of another time, and
    // slots that do not exist.
    Key {
      index: 2,
      generation: 0,
    }
    .pack(),
    Key {
      index: bell,
      generation: 7,
    }
    .pack(),
    Key {
      index: bell + 1,
      generation: 0,
    }
    .pack(),
    u64::MAX,
  ];
  for number in numbers {
    sim.forge(Completion::new(number, 0, none));
  }
  assert_eq!(events(&mut ring), NOTHING);
  assert_eq!(ring.strays(), numbers.len() as u64);
  assert_eq!(ring.in_kernel(), 2);
  assert!(ring.cancel(op));
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["1=cancelled"]);
}

#[test]
fn a_ring_that_was_not_finished_cancels_everything_when_it_goes() {
  let (sim, mut ring) = ring(8);
  let pool = pool();
  let (class, _) = pool.classes().next().unwrap();
  let (socket, far) = adopt(&sim, &mut ring);
  let (closing, _other) = adopt(&sim, &mut ring);
  for token in 0..3 {
    let lease = pool.checkout_slot(class);
    ring.start(Work::Read, Some(socket), token, lease).unwrap();
    start(&mut ring, STANDING, Some(closing), 10 + token);
  }
  turn(&mut ring);
  start(&mut ring, Work::Nop, None, 5);
  ring.close(closing, 1);
  drop(ring);
  assert!(sim.at_end(&far) && !sim.has_instance());
  assert_eq!(sim.finish_orphans(), 0);
  assert_eq!(pool.stats(class).unwrap().free(), 4);
}

#[test]
fn a_setup_that_fails_leaves_nothing_behind() {
  let sizes = sizes(4, 4, 4);
  let sim = Sim::new(Release::V6_18);
  sim.allow_descriptors(3);
  let limit = DescriptorLimit::new(4, 3);
  let refused = Driver::new(sim.clone(), &sizes).unwrap_err();
  assert_eq!(refused, SetupError::Descriptors(limit));
  assert_eq!(sim.calls(Call::Setup), 0);

  sim.allow_descriptors(4);
  sim.refuse(Call::Counter, 1, Errno::MFILE);
  let refused = Driver::new(sim.clone(), &sizes).unwrap_err();
  let expected = SystemRefused::new(Step::Waker, Errno::MFILE);
  assert_eq!(refused, SetupError::System(expected));
  assert_eq!((sim.open(), sim.has_instance()), (0, false));
  assert_eq!(
    RingConfig::new(0, 1).resolve(1),
    Err(RingConfigError::NoOps)
  );
}

/// The ways on which the ring leaks on purpose. CI runs them on their own, with
/// leak checks off.
#[cfg(memslab_leak_tests)]
mod leak {
  use std::panic::{AssertUnwindSafe, catch_unwind};

  use super::*;

  /// A ring whose kernel has a read that no cancel ends, and the pool that the
  /// read's lease is from.
  fn stubborn() -> (Sim, Driver<Sim>, LocalSlabPool, SimFd) {
    let (sim, mut ring) = ring(4);
    let pool = pool();
    let (class, _) = pool.classes().next().unwrap();
    let (socket, far) = adopt(&sim, &mut ring);
    let lease = pool.checkout_slot(class);
    ring.start(Work::Read, Some(socket), 1, lease).unwrap();
    turn(&mut ring);
    sim.rule(|rules| rules.no_cancel = true);
    (sim, ring, pool, far)
  }

  /// The kernel writes into the lease after the ring has gone.
  #[test]
  fn leak_what_the_kernel_still_uses() {
    let (sim, mut ring, pool, _far) = stubborn();
    // The read, and the ring's own poll.
    assert_eq!(ring.finish(Duration::from_millis(50)), 2);
    let before = sim.now();
    drop(ring);
    assert_eq!(sim.now() - before, 1_000_000_000);
    assert!(!sim.has_instance());
    drop(pool);
    assert_eq!(sim.finish_orphans(), 2);
  }

  /// A ring that could not be finished still works, and can be finished later.
  #[test]
  fn leak_nothing_when_the_kernel_gives_in() {
    let (sim, mut ring, pool, far) = stubborn();
    assert_eq!(ring.finish(Duration::ZERO), 2);
    sim.rule(|rules| rules.no_cancel = false);
    assert_eq!(ring.finish(Duration::from_secs(1)), 0);
    turn(&mut ring);
    assert_eq!(ring.in_kernel(), 1);
    drop(ring);
    assert!(sim.at_end(&far));
    let (class, _) = pool.classes().next().unwrap();
    assert_eq!(pool.stats(class).unwrap().free(), 4);
    assert_eq!(sim.finish_orphans(), 0);
  }

  #[test]
  fn leak_after_a_lost_completion() {
    let sim = Sim::new(Release::V6_18);
    let mut ring = Driver::new(sim.clone(), &sizes(4, 4, 4)).unwrap();
    let pool = pool();
    let (class, _) = pool.classes().next().unwrap();
    let (socket, _far) = adopt(&sim, &mut ring);
    let lease = pool.checkout_slot(class);
    ring.start(Work::Read, Some(socket), 1, lease).unwrap();
    turn(&mut ring);
    sim.rule(|rules| rules.no_memory = true);
    assert_eq!(ring.instance.completions().waiting(), 0);
    for number in 0_u64..128 {
      sim.forge(Completion::new(number, 0, IoringCqeFlags::MORE));
    }
    start(&mut ring, Work::Nop, None, 2);
    assert_eq!(ring.turn(Wait::now()), Err(TurnError::Lost));
    let calls = sim.calls(Call::Enter);
    assert_eq!(ring.turn(Wait::forever()), Err(TurnError::Lost));
    // The read, the ring's own poll, and the operation whose completion is lost.
    assert_eq!(ring.finish(Duration::from_secs(1)), 3);
    drop(ring);
    assert_eq!(sim.calls(Call::Enter), calls, "it asks for nothing more");
    drop(pool);
    assert_eq!(sim.finish_orphans(), 2);
  }

  /// A panic in the middle of a turn. Nobody knows what the kernel has.
  #[test]
  fn leak_after_a_panic() {
    let (sim, mut ring, pool, _far) = stubborn();
    sim.rule(|rules| {
      rules.no_cancel = false;
      rules.panic = true;
    });
    start(&mut ring, Work::Nop, None, 2);
    let turned = catch_unwind(AssertUnwindSafe(|| ring.turn(Wait::now())));
    assert!(turned.is_err());
    sim.rule(|rules| rules.panic = false);
    let calls = sim.calls(Call::Enter);
    drop(ring);
    assert_eq!(sim.calls(Call::Enter), calls);
    drop(pool);
    assert_eq!(sim.finish_orphans(), 2);
  }

  /// The caller catches the panic and goes on, and the next methods return. They
  /// do not make the ring forget what has happened.
  #[test]
  fn leak_after_a_panic_that_was_caught() {
    let (sim, mut ring, pool, _far) = stubborn();
    sim.rule(|rules| {
      rules.no_cancel = false;
      rules.panic = true;
    });
    let op = start(&mut ring, Work::Nop, None, 2);
    let turned = catch_unwind(AssertUnwindSafe(|| ring.turn(Wait::now())));
    assert!(turned.is_err());
    sim.rule(|rules| rules.panic = false);
    let calls = sim.calls(Call::Enter);
    assert!(ring.cancel(op));
    assert_eq!(events(&mut ring), NOTHING);
    assert_eq!(ring.turn(Wait::now()), Err(TurnError::Lost));
    assert_ne!(ring.finish(Duration::from_secs(1)), 0);
    drop(ring);
    assert_eq!(sim.calls(Call::Enter), calls, "it asks for nothing more");
    drop(pool);
    assert_eq!(sim.finish_orphans(), 2);
  }
}
