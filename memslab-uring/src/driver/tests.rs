use std::collections::VecDeque;

use memslab::{ClassSpec, PoolConfig};
use proptest::prelude::*;
use rustix::io_uring::IoringCqeFlags;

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

/// One script for each planted defect that `uring.yml` hands to the model. It goes to
/// the place where the defect shows, so that it does not take luck to find it. Without
/// a defect the model has nothing to say about any of them.
mod scripts {
  use super::model::{act::*, run_script};

  /// The poll has completed before its cancel gets to the kernel.
  #[test]
  fn a_cancelled_operation_does_not_go_on() {
    run_script(&[
      [STREAM, 0, 0],
      [STANDING_POLL, 0, 0],
      [TURN, 0, 0],
      [FAR_END, 1, 0],
      [TURN, 0, 0],
      [CANCEL, 0, 0],
      [TURN, 0, 0],
      [EVENTS, 1, 0],
    ]);
  }

  #[test]
  fn a_descriptor_waits_for_its_entries() {
    run_script(&[[STREAM, 0, 0], [POLL, 0, 0], [TURN, 0, 0], [CLOSE, 0, 0]]);
  }

  /// The answer to the cancel comes before the last completion of the poll.
  #[test]
  fn a_slot_waits_for_its_last_completion() {
    run_script(&[
      [STREAM, 0, 0],
      [POLL, 0, 0],
      [TURN, 0, 0],
      [CANCEL, 0, 0],
      [TURN, 0, 0],
      [EVENTS, 2, 0],
    ]);
  }

  #[test]
  fn a_buffer_is_lent_once() {
    run_script(&[[TURN, 0, 0]]);
  }

  /// The bytes and the end are there before the receive.
  #[test]
  fn a_unix_socket_finds_its_end() {
    run_script(&[
      [STREAM, 1, 0],
      [FAR_END, 1, 0],
      [FAR_END, 0, 0],
      [RECEIVE, 0, 0],
    ]);
  }

  #[test]
  fn a_send_goes_on_where_it_has_stopped() {
    run_script(&[[STREAM, 0, 0], [SEND, 8, 0]]);
  }

  /// The kernel ends the receive with an error that names its buffer, and still has
  /// the buffer: that takes its choices 1 and 3, behind a 0 for the call. Then the ring
  /// lends what it can.
  #[test]
  fn a_buffer_that_an_error_has_named_is_not_free() {
    run_script(&[
      [STREAM, 0, 0],
      [FAR_END, 1, 1],
      [RECEIVE, 0, 3],
      [TURN, 0, 0],
      [EVENTS, 1, 0],
      [TURN, 0, 0],
    ]);
  }
}

/// How large a ring is that receives into two slots of one class.
fn sizes(ops: u32, sockets: u32, sq: u32) -> ResolvedRing {
  let config = RingConfig::new(ops, sockets).with_rx(2).with_sq(sq);
  config.resolve_for(1).unwrap()
}

/// A ring for 4 sockets on `sim`, which receives into slots of `pool`.
fn ring_on(sim: &Sim, pool: &LocalSlabPool) -> Driver<Sim> {
  sim.rule(|rules| rules.no_early_close = true);
  Driver::new(sim.clone(), &sizes(8, 4, 8), pool).unwrap()
}

/// A ring over a kernel that does not let a descriptor close too early.
fn ring(ops: u32) -> (Sim, Driver<Sim>) {
  let sim = Sim::new(Release::V6_18);
  sim.rule(|rules| rules.no_early_close = true);
  let ring = Driver::new(sim.clone(), &sizes(ops, 4, 8), &pool()).unwrap();
  (sim, ring)
}

/// A pool with one size class, of 4 slots.
fn pool() -> LocalSlabPool {
  pool_of(4)
}

fn pool_of(slots: u16) -> LocalSlabPool {
  let config = PoolConfig::new().with_classes(&[ClassSpec::at_least(1, slots)]);
  LocalSlabPool::new(config).unwrap()
}

/// How many slots of its one class the pool has left.
fn free(pool: &LocalSlabPool) -> u16 {
  let (class, _) = pool.classes().next().unwrap();
  pool.stats(class).unwrap().free()
}

const ONCE: Work = Work::Poll {
  events: PollFlags::IN,
  standing: false,
};
const STANDING: Work = Work::Poll {
  events: PollFlags::IN,
  standing: true,
};

/// One end of a TCP connection, which the ring gets, and the other one.
fn adopt(sim: &Sim, ring: &mut Driver<Sim>) -> (Key, SimFd) {
  let (near, far) = sim.connection();
  (ring.adopt(near).unwrap(), far)
}

/// The same, for a pair of Unix sockets.
fn adopt_unix(sim: &Sim, ring: &mut Driver<Sim>) -> (Key, SimFd) {
  let (near, far) = sim.pair();
  (ring.adopt(near).unwrap(), far)
}

fn start(ring: &mut Driver<Sim>, work: Work, socket: Option<Key>, token: u64) -> Key {
  ring.start(work, socket, token, None).unwrap()
}

fn turn(ring: &mut Driver<Sim>) {
  ring.turn(Wait::now()).unwrap();
}

fn short(errno: Errno) -> String {
  match errno {
    Errno::CANCELED => "cancelled".to_owned(),
    Errno::PIPE => "broken".to_owned(),
    _ => errno.to_string(),
  }
}

/// What happened, in short: `token=result` for a trial, `token<bytes` for what a
/// receive has brought, `token!why` for its end, `token>sent/all` for a send, and
/// words for the rest.
fn events(ring: &mut Driver<Sim>) -> Vec<String> {
  let mut events = Vec::new();
  while let Some(happened) = ring.next() {
    events.push(match happened {
      Happened::Accepted { token, result } => match result {
        Ok((_, from)) => format!("{token} accepted from {from:?}"),
        Err(Errno::CANCELED) => format!("{token} accepted nobody"),
        Err(errno) => format!("{token} accepted nobody: {errno}"),
      },
      Happened::Received { token, lease } => {
        format!("{token}<{}", String::from_utf8_lossy(lease.data()))
      }
      Happened::RecvEnded { token, why } => format!("{token}!{why:?}"),
      Happened::Connected { token, result } => match result {
        Ok(()) => format!("{token} connected"),
        Err(errno) => format!("{token} not connected: {}", short(errno)),
      },
      Happened::Sent {
        token,
        sent,
        failed,
        bytes,
      } => {
        let failed = failed.map_or_else(String::new, |errno| format!(" {}", short(errno)));
        format!("{token}>{sent}/{}{failed}", bytes.data().len())
      }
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
    let (near, _far) = sim.connection();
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
  let mut ring = Driver::new(sim.clone(), &sizes(40, 1, 8), &pool()).unwrap();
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
  let mut ring = Driver::new(sim.clone(), &sizes(200, 1, 256), &pool()).unwrap();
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
  assert_eq!(refused, TurnError::Refused(OsError::new(Errno::AGAIN)));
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
  assert_eq!(refused, TurnError::Refused(OsError::new(Errno::NOMEM)));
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

/// A length that the lease does not hold: nobody sees it, and the lease stays
/// empty.
#[test]
fn a_length_without_its_bytes_is_an_input_output_error() {
  let (sim, mut ring) = ring(2);
  let pool = pool();
  let (class, _) = pool.classes().next().unwrap();
  let (socket, _far) = adopt(&sim, &mut ring);
  let lease = pool.checkout_slot(class);
  let read = ring.start(Work::Read, Some(socket), 1, lease).unwrap();
  turn(&mut ring);
  sim.forge(Completion::new(read.pack(), 4097, IoringCqeFlags::empty()));
  let ended = ring.next();
  assert!(
    matches!(&ended, Some(Happened::Ended { result: Err(Errno::IO), lease: Some(lease), .. })
      if lease.data().is_empty()),
    "{ended:?}"
  );
  assert_eq!(ring.strays(), 1);
}

/// Each entry of a receive has a number of its own. So a second end of an earlier
/// one ends nothing.
#[test]
fn an_entry_ends_once() {
  let (sim, mut ring) = ring(2);
  let (socket, far) = adopt_unix(&sim, &mut ring);
  let op = ring.recv(socket, 0, 1).unwrap();
  sim.send(&far, b"x");
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["1<x"]);
  // The next entry is in the kernel, and the first one ends again.
  turn(&mut ring);
  sim.forge(Completion::new(op.pack(), 0, IoringCqeFlags::empty()));
  assert_eq!(events(&mut ring), NOTHING);
  assert_eq!((ring.strays(), ring.in_kernel()), (1, 2));
  // The handle names the receive all the same.
  assert!(ring.cancel(op));
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["1!Cancelled"]);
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
    op.next().pack(),
    // A cancel that was never sent, the ring's own poll of another time, and
    // slots that do not exist.
    Key::first(2).pack(),
    Key::first(bell).next().pack(),
    Key::first(bell + 1).pack(),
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
  let pool = pool();
  let sim = Sim::new(Release::V6_18);
  sim.allow_descriptors(3);
  let limit = DescriptorLimit::new(4, 3);
  let refused = Driver::new(sim.clone(), &sizes, &pool).unwrap_err();
  assert_eq!(refused, SetupError::Descriptors(limit));
  assert_eq!(sim.calls(Call::Setup), 0);

  sim.allow_descriptors(4);
  sim.refuse(Call::Counter, 1, Errno::MFILE);
  let refused = Driver::new(sim.clone(), &sizes, &pool).unwrap_err();
  let expected = SystemRefused::new(Step::Waker, Errno::MFILE);
  assert_eq!(refused, SetupError::System(expected));
  assert_eq!((sim.open(), sim.has_instance()), (0, false));

  // The buffers are registered after what every instance needs.
  let sim = Sim::new(Release::V6_18);
  sim.refuse(Call::Register, 4, Errno::NOMEM);
  let refused = Driver::new(sim.clone(), &sizes, &pool).unwrap_err();
  let expected = SystemRefused::new(Step::RegisterBuffers, Errno::NOMEM);
  assert_eq!(refused, SetupError::System(expected));
  assert_eq!((sim.open(), sim.has_instance()), (0, false));
  assert_eq!(
    RingConfig::new(0, 1).resolve_for(1),
    Err(RingConfigError::NoOps)
  );
}

/// The next thing that has happened, which has to be bytes.
fn received(ring: &mut Driver<Sim>) -> (u64, SlabLease) {
  match ring.next() {
    Some(Happened::Received { token, lease }) => (token, lease),
    other => panic!("not bytes: {other:?}"),
  }
}

/// The next thing that has happened, which has to be a connection.
fn accepted(ring: &mut Driver<Sim>) -> (u64, Key, Option<SocketAddr>) {
  match ring.next() {
    Some(Happened::Accepted {
      token,
      result: Ok((socket, from)),
    }) => (token, socket, from),
    other => panic!("not a connection: {other:?}"),
  }
}

/// The receive stays in the kernel, and brings what comes in the order in which
/// it came, until the peer has gone.
#[test]
fn a_receive_brings_everything_and_then_the_end() {
  for release in Release::ALL {
    let (sim, pool) = (Sim::new(release), pool());
    let mut ring = ring_on(&sim, &pool);
    let (socket, far) = adopt(&sim, &mut ring);
    ring.recv(socket, 0, 7).unwrap();
    turn(&mut ring);
    assert_eq!((ring.in_kernel(), free(&pool)), (2, 2));
    let taken = sim.taken();
    for piece in [&b"one"[..], b"two", b"three", b"four", b"five"] {
      sim.send(&far, piece);
      ring.turn(Wait::forever()).unwrap();
      let (token, lease) = received(&mut ring);
      assert_eq!((token, lease.data()), (7, piece));
      ring.recycle(lease);
      assert!(ring.next().is_none());
    }
    // One entry was enough for all of them, and the pool had no part in it.
    assert_eq!((sim.taken(), free(&pool)), (taken, 2));
    drop(far);
    ring.turn(Wait::forever()).unwrap();
    assert_eq!(events(&mut ring), ["7!Eof"]);
    // Whoever asks again gets the same answer.
    ring.recv(socket, 0, 8).unwrap();
    turn(&mut ring);
    assert_eq!(events(&mut ring), ["8!Eof"]);
    drop(ring);
    assert_eq!((sim.open(), free(&pool)), (0, 4));
  }
}

/// The same from a Unix socket. It has an entry for each buffer, since one that
/// goes on would not find the end behind the last bytes.
#[test]
fn a_unix_socket_brings_everything_and_then_the_end() {
  for release in Release::ALL {
    let (sim, pool) = (Sim::new(release), pool());
    let mut ring = ring_on(&sim, &pool);
    let (socket, far) = adopt_unix(&sim, &mut ring);
    ring.recv(socket, 0, 7).unwrap();
    for piece in ["one", "two", "three"] {
      sim.send(&far, piece.as_bytes());
      ring.turn(Wait::forever()).unwrap();
      assert_eq!(events(&mut ring), [format!("7<{piece}")]);
    }
    // The bytes and the end are there before the next entry.
    sim.send(&far, b"last");
    drop(far);
    ring.turn(Wait::forever()).unwrap();
    assert_eq!(events(&mut ring), ["7<last"]);
    ring.turn(Wait::forever()).unwrap();
    assert_eq!(events(&mut ring), ["7!Eof"]);
  }
}

/// A connection is of the same kind as the listener that has brought it.
#[test]
fn an_accepted_unix_socket_finds_its_end() {
  let (sim, mut ring) = ring(8);
  let listener = ring.adopt(sim.listener(false)).unwrap();
  ring.accept(listener, 1).unwrap();
  turn(&mut ring);
  let far = sim.connect(sim_listener(&ring, listener), &1_u16.to_ne_bytes());
  sim.send(&far, b"last");
  drop(far);
  ring.turn(Wait::forever()).unwrap();
  let (_, socket, _) = accepted(&mut ring);
  ring.recv(socket, 0, 2).unwrap();
  for expected in ["2<last", "2!Eof"] {
    ring.turn(Wait::forever()).unwrap();
    assert_eq!(events(&mut ring), [expected]);
  }
}

/// The peer resets the connection. What came before is not lost.
#[test]
fn a_reset_fails_behind_the_last_bytes() {
  for release in Release::ALL {
    let (sim, pool) = (Sim::new(release), pool());
    let mut ring = ring_on(&sim, &pool);
    let (socket, far) = adopt(&sim, &mut ring);
    ring.recv(socket, 0, 1).unwrap();
    turn(&mut ring);
    sim.send(&far, b"last");
    sim.reset(far);
    ring.turn(Wait::forever()).unwrap();
    let failed = RecvEnd::Failed(OsError::new(Errno::CONNRESET));
    let expected = ["1<last".to_owned(), format!("1!{failed:?}")];
    assert_eq!(events(&mut ring), expected);
  }
}

/// A message that is longer than a buffer comes in parts.
#[test]
fn a_long_message_takes_several_buffers() {
  let (sim, pool) = (Sim::new(Release::V6_18), pool());
  let mut ring = ring_on(&sim, &pool);
  let (socket, far) = adopt(&sim, &mut ring);
  ring.recv(socket, 0, 0).unwrap();
  let message: Vec<u8> = (0..10_000_u32).map(|number| number as u8).collect();
  sim.send(&far, &message);
  let (mut got, mut lens) = (Vec::new(), Vec::new());
  while got.len() < message.len() {
    ring.turn(Wait::forever()).unwrap();
    while let Some(happened) = ring.next() {
      let Happened::Received { lease, .. } = happened else {
        panic!("not bytes: {happened:?}");
      };
      lens.push(lease.data().len());
      got.extend_from_slice(lease.data());
    }
  }
  assert_eq!(lens, [4096, 4096, 10_000 - 2 * 4096]);
  assert_eq!(got, message);
}

#[test]
fn a_socket_has_one_receive_at_a_time() {
  let (sim, mut ring) = ring(4);
  let (socket, _far) = adopt(&sim, &mut ring);
  let op = ring.recv(socket, 0, 1).unwrap();
  assert_eq!(ring.recv(socket, 0, 2), Err(SubmitError::RecvInFlight));
  assert_eq!(ring.recv(socket, 1, 2), Err(SubmitError::UnknownClass));
  turn(&mut ring);
  assert!(ring.cancel(op));
  turn(&mut ring);
  // It is over when its last event was read, and not before.
  assert_eq!(ring.recv(socket, 0, 2), Err(SubmitError::RecvInFlight));
  assert_eq!(events(&mut ring), ["1!Cancelled"]);
  ring.recv(socket, 0, 2).unwrap();
  ring.close(socket, 3);
  assert_eq!(ring.recv(socket, 0, 4), Err(SubmitError::UnknownSocket));
  assert_eq!(events(&mut ring), ["2!Cancelled", "closed 3"]);
}

#[test]
fn a_receive_without_a_slot_is_refused() {
  let (sim, mut ring) = ring(1);
  let sockets = [(); 2].map(|()| adopt(&sim, &mut ring));
  ring.recv(sockets[0].0, 0, 1).unwrap();
  assert_eq!(ring.recv(sockets[1].0, 0, 2), Err(SubmitError::Full));
  ring.close(sockets[0].0, 3);
  assert_eq!(events(&mut ring), ["1!Cancelled", "closed 3"]);
  // The refusal has left nothing behind.
  ring.recv(sockets[1].0, 0, 2).unwrap();
}

/// Nothing is lost while there is no buffer, and whoever has waited longest goes
/// on first.
#[test]
fn receives_wait_for_buffers_and_go_on_in_turn() {
  for release in Release::ALL {
    let (sim, pool) = (Sim::new(release), pool_of(2));
    let mut ring = ring_on(&sim, &pool);
    let ends: Vec<SimFd> = (0..4)
      .map(|token| {
        let (socket, far) = adopt(&sim, &mut ring);
        ring.recv(socket, 0, token).unwrap();
        far
      })
      .collect();
    turn(&mut ring);
    for (far, byte) in ends.iter().zip(b"abcd") {
      sim.send(far, &[*byte]);
    }
    turn(&mut ring);
    let (mut got, mut held) = (Vec::new(), VecDeque::new());
    let mut read = |ring: &mut Driver<Sim>, held: &mut VecDeque<SlabLease>| {
      while let Some(happened) = ring.next() {
        let Happened::Received { token, lease } = happened else {
          panic!("not bytes: {happened:?}");
        };
        got.push((token, lease.data()[0]));
        held.push_back(lease);
      }
      got.len()
    };
    assert_eq!(read(&mut ring, &mut held), 2);
    assert!(ring.waiting() >= 2);
    assert_eq!((ring.buffers(), free(&pool)), ((0, 0), 0));
    while read(&mut ring, &mut held) < 4 {
      if let Some(lease) = held.pop_front() {
        ring.recycle(lease);
      }
      ring.turn(Wait::up_to(Duration::from_millis(1))).unwrap();
    }
    if release == Release::V6_1 {
      // This one serves the newest first of those that are ready at once.
      got.sort_unstable();
    }
    assert_eq!(got, [(0, b'a'), (1, b'b'), (2, b'c'), (3, b'd')]);
    drop(held);
    turn(&mut ring);
    assert_eq!((ring.waiting(), ring.buffers()), (0, (2, 0)));
  }
}

/// On Linux 6.1 the receive that takes the last buffer ends for want of the next
/// one, though it has nothing left to receive. So it waits here, in front of one
/// that has. When a buffer comes back, the idle one goes on, and the turn must not
/// wait then. The simulated kernel panics in a wait that nothing ends.
#[test]
fn a_turn_does_not_wait_beside_a_free_buffer() {
  for (release, waiting) in Release::ALL.into_iter().zip([2, 1, 1, 1]) {
    let (sim, pool) = (Sim::new(release), pool_of(1));
    let mut ring = ring_on(&sim, &pool);
    let ends = [0, 1].map(|token| {
      let (socket, far) = adopt(&sim, &mut ring);
      ring.recv(socket, 0, token).unwrap();
      far
    });
    turn(&mut ring);
    sim.send(&ends[0], b"a");
    turn(&mut ring);
    let (token, lease) = received(&mut ring);
    assert_eq!((token, lease.data()), (0, &b"a"[..]));
    assert!(ring.next().is_none());
    sim.send(&ends[1], b"b");
    turn(&mut ring);
    assert!(ring.next().is_none());
    assert_eq!(ring.waiting(), waiting);
    ring.recycle(lease);
    for _ in 1..waiting {
      ring.turn(Wait::forever()).unwrap();
      assert!(ring.next().is_none());
    }
    ring.turn(Wait::forever()).unwrap();
    let (token, lease) = received(&mut ring);
    assert_eq!((token, lease.data()), (1, &b"b"[..]));
  }
}

/// A receive that waits has no entry in the kernel. So it ends at once.
#[test]
fn a_receive_that_waits_can_be_ended() {
  let (sim, pool) = (Sim::new(Release::V6_18), pool_of(1));
  let mut ring = ring_on(&sim, &pool);
  let mut ends = Vec::new();
  for token in 0..4 {
    let (socket, far) = adopt(&sim, &mut ring);
    let op = ring.recv(socket, 0, token).unwrap();
    sim.send(&far, &[b'a' + token as u8]);
    ends.push((socket, op, far));
  }
  turn(&mut ring);
  let (_, lease) = received(&mut ring);
  assert!(ring.next().is_none());
  assert_eq!((ring.waiting(), ring.in_kernel()), (3, 2));
  assert!(ring.cancel(ends[1].1));
  ring.turn(Wait::forever()).unwrap();
  assert_eq!(events(&mut ring), ["1!Cancelled"]);
  assert!(ring.close(ends[2].0, 9));
  assert!(sim.at_end(&ends[2].2));
  assert_eq!(events(&mut ring), ["2!Cancelled", "closed 9"]);
  // Another receive on the same socket does not overtake the one that is left.
  ring.recv(ends[1].0, 0, 5).unwrap();
  assert_eq!(ring.waiting(), 2);
  drop(lease);
  ring.turn(Wait::forever()).unwrap();
  let (token, lease) = received(&mut ring);
  assert_eq!((token, lease.data()), (3, &b"d"[..]));
  ring.recycle(lease);
  ring.turn(Wait::forever()).unwrap();
  assert_eq!(events(&mut ring), ["5<b"]);
}

/// When the kernel has no room to say that there is more, a receive ends with
/// bytes. That is not its end.
#[test]
fn a_last_completion_can_bring_bytes() {
  let (sim, mut ring) = ring(2);
  let (socket, far) = adopt(&sim, &mut ring);
  let op = ring.recv(socket, 0, 1).unwrap();
  turn(&mut ring);
  sim.rule(|rules| rules.no_room_for_more = true);
  for piece in ["one", "two", "three"] {
    sim.send(&far, piece.as_bytes());
    ring.turn(Wait::forever()).unwrap();
    assert_eq!(events(&mut ring), [format!("1<{piece}")]);
    turn(&mut ring);
  }
  // Bytes that are there already come before the end that the cancel brings.
  sim.send(&far, b"four");
  ring.turn(Wait::forever()).unwrap();
  assert!(ring.cancel(op));
  assert_eq!(events(&mut ring), ["1<four", "1!Cancelled"]);
  assert_eq!((ring.strays(), ring.in_kernel()), (0, 1));
}

/// The bytes that make the simulated kernel end a receive, in a turn that writes
/// an entry: it takes all entries, then stops the receive, with this choice.
fn stop_with(choice: u8) -> [u8; 3] {
  [0, 1, choice]
}

/// The kernel can end a receive for reasons of its own. The ring writes another
/// entry, but not for ever.
#[test]
fn a_receive_that_keeps_ending_fails() {
  let (sim, mut ring) = ring(2);
  let (socket, far) = adopt(&sim, &mut ring);
  sim.send(&far, b"x");
  ring.recv(socket, 0, 1).unwrap();
  for _ in 0..7 {
    sim.choose(stop_with(1));
    turn(&mut ring);
    assert_eq!(events(&mut ring), NOTHING);
  }
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["1<x"]);
  // A byte has made up for all of them. This turn writes no entry.
  sim.send(&far, b"y");
  sim.choose([1, 1]);
  turn(&mut ring);
  assert_eq!(events(&mut ring), NOTHING);
  for _ in 0..6 {
    sim.choose(stop_with(1));
    turn(&mut ring);
    assert_eq!(events(&mut ring), NOTHING);
  }
  sim.choose(stop_with(1));
  turn(&mut ring);
  let ended = ring.next();
  let failed = RecvEnd::Failed(OsError::new(Errno::CANCELED));
  assert!(matches!(ended, Some(Happened::RecvEnded { token: 1, why }) if why == failed));
}

/// An error names a buffer. One release of the kernel has used it up by then, and
/// another still has it.
#[test]
fn a_buffer_that_an_error_names_is_not_lent_again() {
  for (choice, after) in [(2, (1, 1)), (3, (2, 0))] {
    let (sim, pool) = (Sim::new(Release::V6_18), pool());
    let mut ring = ring_on(&sim, &pool);
    let (socket, far) = adopt(&sim, &mut ring);
    sim.send(&far, b"x");
    ring.recv(socket, 0, 1).unwrap();
    sim.choose(stop_with(choice));
    turn(&mut ring);
    assert_eq!(events(&mut ring), NOTHING);
    assert_eq!(ring.buffers(), (1, 1));
    turn(&mut ring);
    assert_eq!(events(&mut ring), ["1<x"]);
    turn(&mut ring);
    assert_eq!(ring.buffers(), after);
    // At its end the ring gives it back, whoever had it.
    drop(ring);
    assert_eq!(free(&pool), 4);
  }
}

/// The kernel has used up its only buffer in an error, and the ring cannot know
/// that. If the doubtful buffer counted, each turn would let the receive that
/// waits go on, find it ended for want of a buffer, and come back at once.
#[test]
fn a_turn_waits_beside_a_doubtful_buffer() {
  let (sim, pool) = (Sim::new(Release::V6_18), pool_of(1));
  let mut ring = ring_on(&sim, &pool);
  let (socket, far) = adopt(&sim, &mut ring);
  sim.send(&far, b"x");
  ring.recv(socket, 0, 1).unwrap();
  sim.choose(stop_with(2));
  turn(&mut ring);
  assert_eq!(events(&mut ring), NOTHING);
  assert_eq!((ring.buffers(), sim.lent(0).len()), ((0, 1), 0));
  // The receive goes on once more, and finds no buffer.
  turn(&mut ring);
  assert_eq!(events(&mut ring), NOTHING);
  assert_eq!(ring.waiting(), 1);
  let (taken, before) = (sim.taken(), sim.now());
  ring.turn(Wait::up_to(Duration::from_millis(1))).unwrap();
  assert_eq!((sim.taken(), sim.now() - before), (taken, 1_000_000));
  assert_eq!((ring.waiting(), ring.strays()), (1, 0));
}

/// A slot that has to be wiped goes through the pool, and one too many does.
#[test]
fn a_buffer_goes_back_to_the_pool_where_it_has_to() {
  let sim = Sim::new(Release::V6_18);
  let class = [ClassSpec::at_least(1, 4)];
  let config = PoolConfig::new().with_classes(&class);
  let pool = LocalSlabPool::new(config.with_zeroize_on_return(true)).unwrap();
  let mut ring = ring_on(&sim, &pool);
  let (socket, far) = adopt(&sim, &mut ring);
  ring.recv(socket, 0, 1).unwrap();
  sim.send(&far, b"secret");
  turn(&mut ring);
  let (_, lease) = received(&mut ring);
  assert_eq!((ring.buffers().0, free(&pool)), (1, 2));
  ring.recycle(lease);
  assert_eq!((ring.buffers().0, free(&pool)), (1, 3));

  let (sim, pool) = (Sim::new(Release::V6_18), self::pool());
  let mut ring = ring_on(&sim, &pool);
  let (socket, far) = adopt(&sim, &mut ring);
  ring.recv(socket, 0, 1).unwrap();
  sim.send(&far, b"x");
  turn(&mut ring);
  let (_, lease) = received(&mut ring);
  // The next turn lends another slot in its place.
  turn(&mut ring);
  assert_eq!((ring.buffers().0, free(&pool)), (2, 1));
  ring.recycle(lease);
  assert_eq!((ring.buffers().0, free(&pool)), (2, 2));
}

fn send(ring: &mut Driver<Sim>, socket: Key, bytes: impl Into<TxBuf>, token: u64) -> Key {
  match ring.send(socket, bytes.into(), token) {
    Ok(op) => op,
    Err((error, _)) => panic!("{error}"),
  }
}

/// The next thing that has happened, which has to be a send that is over.
fn sent(ring: &mut Driver<Sim>) -> TxBuf {
  match ring.next() {
    Some(Happened::Sent { bytes, .. }) => bytes,
    other => panic!("not a send: {other:?}"),
  }
}

/// The bytes go out, and their memory comes back, whatever it is.
#[test]
fn a_send_gives_its_bytes_back() {
  for release in Release::ALL {
    let (sim, pool) = (Sim::new(release), pool());
    let mut ring = ring_on(&sim, &pool);
    let (socket, far) = adopt(&sim, &mut ring);
    let (class, _) = pool.classes().next().unwrap();
    let mut lease = pool.checkout_slot(class).unwrap();
    lease.extend_from_slice(b"a lease, ").unwrap();
    let place = lease.as_ptr();
    send(&mut ring, socket, lease, 1);
    turn(&mut ring);
    match sent(&mut ring) {
      TxBuf::Lease(lease) => assert_eq!(lease.as_ptr(), place),
      other => panic!("not the lease: {other:?}"),
    }
    let vec = b"a vector, ".to_vec();
    let place = vec.as_ptr();
    send(&mut ring, socket, vec, 2);
    turn(&mut ring);
    match sent(&mut ring) {
      TxBuf::Vec(vec) => assert_eq!(vec.as_ptr(), place),
      other => panic!("not the vector: {other:?}"),
    }
    send(&mut ring, socket, Vec::new(), 3);
    turn(&mut ring);
    assert_eq!(events(&mut ring), ["3>0/0"]);
    assert_eq!(sim.read(&far, 99), b"a lease, a vector, ");
  }
}

/// Each socket gets a reader of the one message. Its slot goes back to the pool with
/// the last of them, and not before.
#[test]
fn one_message_goes_to_many() {
  let (sim, pool) = (Sim::new(Release::V6_18), pool());
  let mut ring = ring_on(&sim, &pool);
  let (class, _) = pool.classes().next().unwrap();
  let mut lease = pool.checkout_slot(class).unwrap();
  lease.extend_from_slice(b"news").unwrap();
  let news = lease.into_shared().unwrap();
  let mut fars = Vec::new();
  for token in 0..4 {
    let (socket, far) = adopt(&sim, &mut ring);
    send(&mut ring, socket, news.clone(), token);
    fars.push(far);
  }
  let place = news.data().as_ptr();
  drop(news);
  turn(&mut ring);
  let before = free(&pool);
  for _ in 0..4 {
    assert_eq!(free(&pool), before);
    match sent(&mut ring) {
      TxBuf::Shared(reader) => assert_eq!(reader.data().as_ptr(), place),
      other => panic!("not a reader: {other:?}"),
    }
  }
  assert_eq!(free(&pool), before + 1);
  for far in &fars {
    assert_eq!(sim.read(far, 9), b"news");
  }
}

/// A socket takes 6,000 bytes. The ring goes on with the rest when the peer has
/// read some, and says so once.
#[test]
fn a_long_send_goes_on_by_itself() {
  let (sim, mut ring) = ring(2);
  let (socket, far) = adopt(&sim, &mut ring);
  let bytes: Vec<u8> = (0..14_000_u32).map(|at| (at / 9) as u8).collect();
  send(&mut ring, socket, bytes.clone(), 1);
  let mut got = Vec::new();
  for part in [6000, 6000, 2000] {
    // The first turn sends, and the second one finds no room.
    for _ in 0..2 {
      turn(&mut ring);
      assert_eq!(sim.unread(&far), part);
      if part == 2000 {
        assert_eq!(events(&mut ring), ["1>14000/14000"]);
        break;
      }
      assert_eq!(events(&mut ring), NOTHING);
    }
    got.extend(sim.read(&far, usize::MAX));
  }
  assert_eq!(got, bytes);
  // Three entries, and the ring's own poll.
  assert_eq!(sim.taken(), 4);
}

#[test]
fn a_socket_has_one_send_at_a_time() {
  let (sim, mut ring) = ring(2);
  let (socket, far) = adopt(&sim, &mut ring);
  let (other, _other_far) = adopt(&sim, &mut ring);
  send(&mut ring, socket, vec![1], 1);
  let (error, bytes) = ring.send(socket, vec![2].into(), 2).unwrap_err();
  assert_eq!((error, bytes.data()), (SubmitError::SendInFlight, &[2][..]));
  ring.recv(other, 0, 3).unwrap();
  let (error, bytes) = ring.send(other, vec![4].into(), 4).unwrap_err();
  assert_eq!((error, bytes.data()), (SubmitError::Full, &[4][..]));
  turn(&mut ring);
  // It is over when its event was read, and not before.
  let (error, _) = ring.send(socket, vec![5].into(), 5).unwrap_err();
  assert_eq!(error, SubmitError::SendInFlight);
  assert_eq!(events(&mut ring), ["1>1/1"]);
  send(&mut ring, socket, vec![5], 5);
  ring.close(socket, 6);
  let (error, bytes) = ring.send(socket, vec![7].into(), 7).unwrap_err();
  assert_eq!(
    (error, bytes.data()),
    (SubmitError::UnknownSocket, &[7][..])
  );
  assert_eq!(events(&mut ring), ["5>0/1 cancelled", "closed 6"]);
  assert_eq!(sim.read(&far, 9), [1]);
}

/// One send is cancelled while it waits for room, one when it has sent a part that
/// nobody has read of yet, and one goes with its socket. None of them goes on.
#[test]
fn a_send_that_was_cancelled_does_not_go_on() {
  let (sim, mut ring) = ring(2);
  let (socket, far) = adopt(&sim, &mut ring);
  let op = send(&mut ring, socket, vec![1; 7000], 1);
  turn(&mut ring);
  assert!(ring.cancel(op));
  assert_eq!(events(&mut ring), ["1>6000/7000 cancelled"]);
  turn(&mut ring);
  let op = send(&mut ring, socket, vec![2; 10], 2);
  turn(&mut ring);
  assert!(ring.cancel(op));
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["2>0/10 cancelled"]);
  send(&mut ring, socket, vec![3; 10], 3);
  turn(&mut ring);
  ring.close(socket, 4);
  assert_eq!(events(&mut ring), NOTHING);
  assert!(!sim.is_alone(&far), "an entry names the descriptor");
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["3>0/10 cancelled", "closed 4"]);
  assert_eq!(sim.read(&far, usize::MAX), [1; 6000]);
  assert!(sim.is_alone(&far));
}

/// Nobody is at the other end. TCP finds out only when the answer to some bytes has
/// come.
#[test]
fn a_send_to_nobody_fails() {
  let (sim, mut ring) = ring(2);
  let (unix, far) = adopt_unix(&sim, &mut ring);
  drop(far);
  let (tcp, far) = adopt(&sim, &mut ring);
  drop(far);
  for expected in [["1>0/3 broken", "2>3/3"], ["1>0/3 broken", "2>0/3 broken"]] {
    send(&mut ring, unix, vec![1; 3], 1);
    send(&mut ring, tcp, vec![2; 3], 2);
    turn(&mut ring);
    assert_eq!(events(&mut ring), expected);
  }
}

/// The kernel can end a send for reasons of its own. The ring writes another entry,
/// but not for ever, unless bytes have moved.
#[test]
fn a_send_that_keeps_ending_fails() {
  // It takes all entries, and then ends the send with an interrupt.
  let interrupt = [0, 1, 0];
  let (sim, mut ring) = ring(2);
  let (socket, far) = adopt(&sim, &mut ring);
  turn(&mut ring);
  send(&mut ring, socket, vec![1; 6100], 1);
  for _ in 0..7 {
    sim.choose(interrupt);
    turn(&mut ring);
    assert_eq!(events(&mut ring), NOTHING);
  }
  turn(&mut ring);
  assert_eq!(events(&mut ring), NOTHING);
  assert_eq!(sim.read(&far, usize::MAX).len(), 6000);
  // Now it counts from the start again.
  for _ in 0..7 {
    sim.choose(interrupt);
    turn(&mut ring);
    assert_eq!(events(&mut ring), NOTHING);
  }
  sim.choose(interrupt);
  turn(&mut ring);
  let failed = format!("1>6000/6100 {}", Errno::INTR);
  assert_eq!(events(&mut ring), [failed]);
}

/// The kernel says that it has taken none of the bytes, and names no error.
#[test]
fn a_send_that_takes_nothing_is_an_input_output_error() {
  let (sim, mut ring) = ring(2);
  let (socket, _far) = adopt(&sim, &mut ring);
  sim.fill(ring.descriptor(socket).unwrap());
  let op = send(&mut ring, socket, vec![1; 3], 1);
  turn(&mut ring);
  sim.forge(Completion::new(op.pack(), 0, IoringCqeFlags::empty()));
  let expected = format!("1>0/3 {}", Errno::IO);
  assert_eq!(events(&mut ring), [expected]);
}

#[test]
fn a_connect_ends_when_there_is_an_answer() {
  let (sim, mut ring) = ring(8);
  let listener = sim.listener(true);
  let to = sim.address(&listener);
  let socket = ring.adopt(sim.socket()).unwrap();
  ring.connect(socket, to, 1).unwrap();
  assert_eq!(events(&mut ring), NOTHING);
  ring.turn(Wait::forever()).unwrap();
  assert_eq!(events(&mut ring), ["1 connected"]);
  let far = sim.accept(&listener);
  send(&mut ring, socket, b"hello".to_vec(), 2);
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["2>5/5"]);
  assert_eq!(sim.read(&far, 9), b"hello");

  // Nobody listens there any more.
  drop(listener);
  let refused = ring.adopt(sim.socket()).unwrap();
  ring.connect(refused, to, 3).unwrap();
  ring.turn(Wait::forever()).unwrap();
  let expected = format!("3 not connected: {}", Errno::CONNREFUSED);
  assert_eq!(events(&mut ring), [expected]);
}

/// Nobody answers. A connect can be ended before it has an entry, and after that.
/// Then the socket is of no use any more.
#[test]
fn a_connect_that_waits_can_be_ended() {
  let (sim, mut ring) = ring(8);
  let full = sim.listener_for(0, true);
  let to = sim.address(&full);
  let socket = ring.adopt(sim.socket()).unwrap();
  let early = ring.connect(socket, to, 1).unwrap();
  assert!(ring.cancel(early));
  assert_eq!(events(&mut ring), ["1 not connected: cancelled"]);
  let late = ring.connect(socket, to, 2).unwrap();
  turn(&mut ring);
  assert!(ring.cancel(late));
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["2 not connected: cancelled"]);
  ring.connect(socket, to, 3).unwrap();
  turn(&mut ring);
  let already = format!("3 not connected: {}", Errno::ALREADY);
  assert_eq!(events(&mut ring), [already]);

  let socket = ring.adopt(sim.socket()).unwrap();
  ring.connect(socket, to, 4).unwrap();
  turn(&mut ring);
  ring.close(socket, 5);
  assert_eq!(ring.connect(socket, to, 6), Err(SubmitError::UnknownSocket));
  turn(&mut ring);
  let expected = ["4 not connected: cancelled", "closed 5"];
  assert_eq!(events(&mut ring), expected);
}

/// A shutdown takes effect at once. The other direction goes on.
#[test]
fn one_direction_can_end() {
  let (sim, mut ring) = ring(8);
  let (socket, far) = adopt(&sim, &mut ring);
  ring.recv(socket, 0, 1).unwrap();
  sim.fill(ring.descriptor(socket).unwrap());
  send(&mut ring, socket, vec![1], 2);
  turn(&mut ring);
  assert_eq!(ring.shutdown(socket, Shutdown::Write), Ok(()));
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["2>0/1 broken"]);
  sim.send(&far, b"still here");
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["1<still here"]);

  let alone = ring.adopt(sim.socket()).unwrap();
  let refused = ShutdownError::Refused(OsError::new(Errno::NOTCONN));
  assert_eq!(ring.shutdown(alone, Shutdown::Both), Err(refused));
  ring.close(alone, 3);
  let unknown = Err(ShutdownError::UnknownSocket);
  assert_eq!(ring.shutdown(alone, Shutdown::Both), unknown);
}

/// With the direction in which a socket receives, its receive ends. What has come by
/// then is still there for another one, and the end behind it. The simulated kernel
/// panics in a wait that nothing ends.
#[test]
fn a_receive_ends_with_its_direction() {
  for how in [Shutdown::Read, Shutdown::Both] {
    let (sim, mut ring) = ring(8);
    let ends = [adopt(&sim, &mut ring), adopt_unix(&sim, &mut ring)];
    for (socket, far) in &ends {
      ring.recv(*socket, 0, 1).unwrap();
      turn(&mut ring);
      sim.send(far, b"abc");
      assert_eq!(ring.shutdown(*socket, how), Ok(()));
      turn(&mut ring);
      assert_eq!(events(&mut ring), ["1!Cancelled"]);
      ring.recv(*socket, 0, 2).unwrap();
      for expected in ["2<abc", "2!Eof"] {
        ring.turn(Wait::forever()).unwrap();
        assert_eq!(events(&mut ring), [expected]);
      }
    }
  }
}

/// The `sockaddr` of 192.0.2.1, port 7.
fn peer() -> Vec<u8> {
  [&2_u16.to_ne_bytes()[..], &[0, 7, 192, 0, 2, 1], &[0; 8]].concat()
}

#[test]
fn an_accept_brings_a_connection_and_its_address() {
  let (sim, mut ring) = ring(8);
  let listener = ring.adopt(sim.listener(true)).unwrap();
  for token in [1, 2] {
    ring.accept(listener, token).unwrap();
  }
  turn(&mut ring);
  // Both have a place for their connection. One is left.
  let (_, _far) = adopt(&sim, &mut ring);
  assert_eq!(ring.accept(listener, 3), Err(SubmitError::Full));
  assert!(ring.adopt(sim.connection().0).is_err());

  let far = sim.connect(sim_listener(&ring, listener), &peer());
  ring.turn(Wait::forever()).unwrap();
  let (token, socket, from) = accepted(&mut ring);
  assert_eq!((token, from), (1, Some("192.0.2.1:7".parse().unwrap())));
  ring.recv(socket, 0, 4).unwrap();
  sim.send(&far, b"hello");
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["4<hello"]);

  // A peer without an address of its own.
  let _unix = sim.connect(sim_listener(&ring, listener), &1_u16.to_ne_bytes());
  ring.turn(Wait::forever()).unwrap();
  let (token, _, from) = accepted(&mut ring);
  assert_eq!((token, from), (2, None));
}

/// The descriptor of a listener that the ring owns.
fn sim_listener(ring: &Driver<Sim>, listener: Key) -> &SimFd {
  ring.descriptor(listener).unwrap()
}

/// The place that an accept has kept is free again when it brings nobody.
#[test]
fn an_accept_that_brings_nobody_gives_its_place_back() {
  let (sim, mut ring) = ring(8);
  let listener = ring.adopt(sim.listener(true)).unwrap();
  let (stream, far) = adopt(&sim, &mut ring);
  let accepts = [1, 2].map(|token| ring.accept(listener, token).unwrap());
  assert_eq!(ring.accept(stream, 3), Err(SubmitError::Full));
  // One is cancelled before it has an entry, and one after that.
  assert!(ring.cancel(accepts[0]));
  assert_eq!(events(&mut ring), ["1 accepted nobody"]);
  turn(&mut ring);
  assert!(ring.cancel(accepts[1]));
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["2 accepted nobody"]);
  // A stream has nobody to bring.
  ring.accept(stream, 3).unwrap();
  turn(&mut ring);
  let nobody = format!("3 accepted nobody: {}", Errno::INVAL);
  assert_eq!(events(&mut ring), [nobody]);
  for _ in 0..2 {
    adopt(&sim, &mut ring);
  }
  assert_eq!(ring.accept(listener, 4), Err(SubmitError::Full));
  drop(far);
}

/// A cancel can come too late. Then there is a connection, and somebody has to
/// have it.
#[test]
fn an_accept_that_was_cancelled_can_bring_a_connection() {
  let (sim, mut ring) = ring(8);
  let listener = ring.adopt(sim.listener(true)).unwrap();
  let accept = ring.accept(listener, 1).unwrap();
  turn(&mut ring);
  let far = sim.connect(sim_listener(&ring, listener), &peer());
  ring.turn(Wait::forever()).unwrap();
  assert!(ring.cancel(accept));
  let (_, socket, _) = accepted(&mut ring);
  assert!(ring.descriptor(socket).is_some() && !sim.at_end(&far));
  // The same, and nobody reads it: the connection goes with the ring.
  ring.accept(listener, 2).unwrap();
  let unread = sim.connect(sim_listener(&ring, listener), &peer());
  ring.turn(Wait::forever()).unwrap();
  drop(ring);
  assert!(sim.at_end(&far) && sim.at_end(&unread));
  assert_eq!(sim.open(), 2);
}

#[test]
fn a_listener_closes_behind_its_accepts() {
  let (sim, mut ring) = ring(8);
  let listener = ring.adopt(sim.listener(true)).unwrap();
  ring.accept(listener, 1).unwrap();
  turn(&mut ring);
  ring.accept(listener, 2).unwrap();
  ring.close(listener, 3);
  turn(&mut ring);
  let expected = ["2 accepted nobody", "1 accepted nobody", "closed 3"];
  assert_eq!(events(&mut ring), expected);
  assert_eq!(ring.accept(listener, 4), Err(SubmitError::UnknownSocket));
}

/// Receives on two size classes of one pool use independent buffer rings,
/// wait queues, recycling routes, and doubtful-buffer accounting.
#[test]
fn receives_use_each_size_class_independently() {
  let classes = [ClassSpec::new(4096, 1), ClassSpec::new(8192, 2)];
  let pool = LocalSlabPool::new(PoolConfig::new().with_classes(&classes)).unwrap();
  let (c0, c1) = (
    pool.classes().next().unwrap().0,
    pool.classes().nth(1).unwrap().0,
  );
  let sizes = RingConfig::new(8, 4).with_rx(2).resolve(&pool).unwrap();
  let sim = Sim::new(Release::V6_18);
  sim.rule(|rules| rules.no_early_close = true);
  let mut ring = Driver::new(sim.clone(), &sizes, &pool).unwrap();

  let (s0a, far0a) = adopt(&sim, &mut ring);
  let (s0b, far0b) = adopt(&sim, &mut ring);
  let (s1, far1) = adopt(&sim, &mut ring);
  ring.recv(s0a, 0, 1).unwrap();
  ring.recv(s0b, 0, 2).unwrap();
  ring.recv(s1, 1, 3).unwrap();
  turn(&mut ring);
  assert_eq!(ring.buffers(), (3, 0));

  // Class 1 receives 6000 bytes into a single 8 KiB slot, and recycles to class 1.
  let big = vec![0xAB; 6000];
  sim.send(&far1, &big);
  ring.turn(Wait::forever()).unwrap();
  let (token, lease1) = received(&mut ring);
  assert_eq!(token, 3);
  assert_eq!(lease1.slot().map(|(class, _)| class), Some(c1));
  assert_eq!(lease1.data(), &big[..]);
  ring.recycle(lease1);
  assert_eq!(pool.stats(c1).unwrap().free(), 0);
  assert_eq!(ring.buffers(), (3, 0));

  // Exhaust class 0's sole slot and hold it so s0b waits on group 0.
  sim.send(&far0a, b"hold0");
  sim.send(&far0b, b"wait0");
  turn(&mut ring);
  let (token, held0) = received(&mut ring);
  assert_eq!((token, held0.slot().map(|(class, _)| class)), (1, Some(c0)));
  assert!(ring.next().is_none());
  assert_eq!(ring.waiting(), 1);

  // While group 0 is exhausted and waiting, group 1 still receives immediately.
  sim.send(&far1, b"class1-ok");
  ring.turn(Wait::forever()).unwrap();
  let (token, lease1) = received(&mut ring);
  assert_eq!((token, lease1.data()), (3, &b"class1-ok"[..]));
  assert_eq!(lease1.slot().map(|(class, _)| class), Some(c1));
  ring.recycle(lease1);

  // A doubtful buffer on group 1 does not affect group 0.
  sim.send(&far1, b"after-doubt");
  sim.choose([1, 2]);
  turn(&mut ring);
  assert_eq!(events(&mut ring), NOTHING);
  assert_eq!(ring.buffers(), (1, 1));
  turn(&mut ring);
  assert_eq!(events(&mut ring), ["3<after-doubt"]);

  // Recycling class 0's slot unblocks s0b.
  ring.recycle(held0);
  ring.turn(Wait::forever()).unwrap();
  assert_eq!(events(&mut ring), ["2<wait0"]);
  drop(ring);
  assert_eq!(
    (
      pool.stats(c0).unwrap().free(),
      pool.stats(c1).unwrap().free()
    ),
    (1, 2)
  );
}

/// Linux 6.1 workers can return a provided buffer with 0 bytes at EOF. The
/// slot must go back to its pool, never surface as an empty `Received`, and
/// the receive must still end with `RecvEnd::Eof`.
#[test]
fn an_empty_buffer_at_eof_returns_its_slot_and_ends_with_eof() {
  let (sim, pool) = (Sim::new(Release::V6_18), pool());
  let mut ring = ring_on(&sim, &pool);
  let (socket, _far) = adopt(&sim, &mut ring);
  let op = ring.recv(socket, 0, 1).unwrap();
  turn(&mut ring);
  assert_eq!((ring.buffers(), free(&pool)), ((2, 0), 2));

  // Non-last empty buffer (MORE set): slot returns to pool, no event emitted.
  let more_buf0 = IoringCqeFlags::BUFFER | IoringCqeFlags::MORE;
  sim.forge(Completion::new(op.pack(), 0, more_buf0));
  assert_eq!(events(&mut ring), NOTHING);
  assert_eq!((ring.buffers(), free(&pool)), ((1, 0), 3));

  // Final empty buffer (no MORE, bid 1): slot returns to pool and ends as Eof.
  let last_buf1 = IoringCqeFlags::from_bits_retain(IoringCqeFlags::BUFFER.bits() | (1 << 16));
  sim.forge(Completion::new(op.pack(), 0, last_buf1));
  assert_eq!(events(&mut ring), ["1!Eof"]);
  assert_eq!((ring.buffers(), free(&pool)), ((0, 0), 4));
  drop(ring);
  assert_eq!(free(&pool), 4);
}

/// When a batch spans more than one submission queue and `make_room` is refused
/// for lack of memory, neither the written SQ entries nor the still-queued ops
/// are lost, and the next turn delivers all of them.
#[test]
fn make_room_failure_preserves_queued_and_written_entries() {
  let sim = Sim::new(Release::V6_18);
  sim.rule(|rules| rules.no_early_close = true);
  let mut ring = Driver::new(sim.clone(), &sizes(12, 1, 4), &pool()).unwrap();
  // Arm the bell first so all 4 SQ slots belong to the batch below.
  turn(&mut ring);
  for token in 0..10 {
    start(&mut ring, Work::Nop, None, token);
  }
  let calls = sim.calls(Call::Enter);
  sim.refuse(Call::Enter, calls + 1, Errno::AGAIN);
  sim.refuse(Call::Enter, calls + 2, Errno::NOMEM);
  assert_eq!(
    ring.turn(Wait::now()),
    Err(TurnError::Refused(OsError::new(Errno::AGAIN)))
  );
  assert_eq!(
    ring.turn(Wait::now()),
    Err(TurnError::Refused(OsError::new(Errno::NOMEM)))
  );
  turn(&mut ring);
  let got = events(&mut ring);
  let expected: Vec<String> = (0..10).map(|t| format!("{t}=0")).collect();
  assert_eq!(got, expected);
  assert_eq!(ring.strays(), 0);
}

/// A marked receive whose unread completion is `NOBUFS` or a transient error
/// ends as `Cancelled` instead of waiting or retrying; a marked send whose
/// unread completion is a transient error ends as `CANCELED` instead of retrying.
#[test]
fn a_marked_op_on_nobufs_or_transient_error_ends_as_cancelled() {
  // Case 1: NOBUFS sitting unread in CQ when recv is cancelled.
  {
    let (sim, pool) = (Sim::new(Release::V6_18), pool_of(1));
    let mut ring = ring_on(&sim, &pool);
    let (s0, far0) = adopt(&sim, &mut ring);
    let (s1, far1) = adopt(&sim, &mut ring);
    ring.recv(s0, 0, 1).unwrap();
    let op1 = ring.recv(s1, 0, 2).unwrap();
    turn(&mut ring);
    sim.send(&far0, b"a");
    sim.send(&far1, b"b");
    turn(&mut ring);
    // op1's NOBUFS CQE is now unread in CQ; cancel before reading events.
    assert!(ring.cancel(op1));
    assert_eq!(events(&mut ring), ["1<a", "2!Cancelled"]);
    assert_eq!(ring.waiting(), 0);
  }

  // Case 2: transient INTR on recv and send sitting unread in CQ when cancelled.
  let (sim, mut ring) = ring(4);
  let (sr, far_r) = adopt(&sim, &mut ring);
  let (ss, _far_s) = adopt(&sim, &mut ring);
  turn(&mut ring);
  sim.send(&far_r, b"x");
  let recv_op = ring.recv(sr, 0, 10).unwrap();
  sim.choose(stop_with(3));
  turn(&mut ring);
  assert!(ring.cancel(recv_op));
  assert_eq!(events(&mut ring), ["10!Cancelled"]);

  let send_op = send(&mut ring, ss, vec![1; 8], 11);
  // Take all entries, then fail the send with INTR (choice 0) or NOMEM (choice 1).
  sim.choose([0, 1, 0]);
  turn(&mut ring);
  assert!(ring.cancel(send_op));
  assert_eq!(events(&mut ring), ["11>0/8 cancelled"]);
  assert_eq!(ring.strays(), 0);
}

/// Filling the operation table while socket slots remain refuses `accept` with
/// `Full` without leaking the reserved socket slot, and refuses `connect` cleanly.
#[test]
fn accept_and_connect_when_ops_are_full_leak_no_socket_place() {
  let sim = Sim::new(Release::V6_18);
  sim.rule(|rules| rules.no_early_close = true);
  let mut ring = Driver::new(sim.clone(), &sizes(1, 4, 4), &pool()).unwrap();
  let listener = ring.adopt(sim.listener(true)).unwrap();
  let to = sim.address(sim_listener(&ring, listener));
  let busy = start(&mut ring, Work::Nop, None, 1);

  assert_eq!(ring.accept(listener, 2), Err(SubmitError::Full));
  let unconnected = ring.adopt(sim.socket()).unwrap();
  assert_eq!(ring.connect(unconnected, to, 3), Err(SubmitError::Full));
  // All 2 remaining socket places are still available (4 total).
  let _s2 = adopt(&sim, &mut ring);
  let _s3 = adopt(&sim, &mut ring);
  assert!(ring.adopt(sim.connection().0).is_err());

  turn(&mut ring);
  assert_eq!(events(&mut ring), ["1=0"]);
  assert!(!ring.cancel(busy));
}

/// An accept decodes an IPv6 peer address including port, flowinfo, and scope_id.
#[test]
fn an_accept_reads_an_ipv6_peer_address() {
  use core::net::{Ipv6Addr, SocketAddrV6};

  let (sim, mut ring) = ring(4);
  let listener = ring.adopt(sim.listener(true)).unwrap();
  ring.accept(listener, 1).unwrap();
  turn(&mut ring);

  let want = SocketAddrV6::new(
    "2001:db8::7".parse::<Ipv6Addr>().unwrap(),
    443,
    0x0102_0304,
    9,
  );
  let raw: Vec<u8> = [
    &10_u16.to_ne_bytes()[..],
    &want.port().to_be_bytes()[..],
    &want.flowinfo().to_ne_bytes()[..],
    &want.ip().octets()[..],
    &want.scope_id().to_ne_bytes()[..],
  ]
  .concat();
  assert_eq!(raw.len(), 28);
  let _far = sim.connect(sim_listener(&ring, listener), &raw);
  ring.turn(Wait::forever()).unwrap();
  let (token, _socket, from) = accepted(&mut ring);
  assert_eq!((token, from), (1, Some(SocketAddr::V6(want))));
}

/// Closing an idle socket with no operations suppresses a forever wait on its
/// own, and an error on the internal waker poll disarms and re-arms cleanly.
#[test]
fn closed_idle_socket_alone_and_bell_error_recovery() {
  let (sim, mut ring) = ring(2);
  turn(&mut ring);
  let (socket, _far) = adopt(&sim, &mut ring);
  assert!(ring.close(socket, 42));
  // No op ended; only `sockets.has_closed()` suppresses the wait.
  ring.turn(Wait::forever()).unwrap();
  assert_eq!(events(&mut ring), ["closed 42"]);

  // Forge a CANCELED completion for the armed bell poll.
  let bell = Key::first(2 + CANCELS);
  sim.forge(Completion::new(
    bell.pack(),
    -Errno::CANCELED.raw_os_error(),
    IoringCqeFlags::empty(),
  ));
  assert_eq!(events(&mut ring), NOTHING);
  assert_eq!(ring.in_kernel(), 0);
  // Next turn re-arms the bell so subsequent wakes work.
  turn(&mut ring);
  assert_eq!(ring.in_kernel(), 1);
  let counter = Arc::clone(ring.counter());
  sim.signal(&counter);
  ring.turn(Wait::forever()).unwrap();
  assert_eq!(events(&mut ring), ["woken"]);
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

  /// The kernel writes to the buffers, and to the field of an accept, after the
  /// ring has gone.
  #[test]
  fn leak_the_buffers_and_the_fields_that_the_kernel_has() {
    let (sim, pool) = (Sim::new(Release::V6_1), pool());
    let mut ring = ring_on(&sim, &pool);
    let (socket, _far) = adopt(&sim, &mut ring);
    let listener = ring.adopt(sim.listener(true)).unwrap();
    ring.recv(socket, 0, 1).unwrap();
    ring.accept(listener, 2).unwrap();
    turn(&mut ring);
    sim.rule(|rules| rules.no_cancel = true);
    // The receive, the accept, and the ring's own poll.
    assert_eq!(ring.finish(Duration::ZERO), 3);
    drop(ring);
    drop(pool);
    assert_eq!(sim.finish_orphans(), 3);
  }

  /// The kernel reads the bytes of three sends after the ring has gone.
  #[test]
  fn leak_the_bytes_that_the_kernel_reads() {
    let (sim, pool) = (Sim::new(Release::V6_1), pool());
    let mut ring = ring_on(&sim, &pool);
    let (class, _) = pool.classes().next().unwrap();
    let mut lease = pool.checkout_slot(class).unwrap();
    lease.extend_from_slice(b"some bytes").unwrap();
    let mut other = pool.checkout_slot(class).unwrap();
    other.extend_from_slice(b"for many").unwrap();
    let sends = [
      TxBuf::from(lease),
      TxBuf::from(vec![7; 100]),
      TxBuf::from(other.into_shared().unwrap()),
    ];
    let mut fars = Vec::new();
    for (token, bytes) in (1..).zip(sends) {
      let (socket, far) = adopt(&sim, &mut ring);
      sim.fill(ring.descriptor(socket).unwrap());
      send(&mut ring, socket, bytes, token);
      fars.push(far);
    }
    turn(&mut ring);
    sim.rule(|rules| rules.no_cancel = true);
    // The sends, and the ring's own poll.
    assert_eq!(ring.finish(Duration::ZERO), 4);
    drop(ring);
    drop(pool);
    assert_eq!(sim.finish_orphans(), 4);
  }

  /// A ring for which bytes and a connection have come, and the other ends of its
  /// connections. The completions of both lie behind one that a receive never had, if
  /// there is one: a length, and the flags.
  fn misled(forged: Option<(i32, u32)>) -> (Sim, LocalSlabPool, Driver<Sim>, [SimFd; 3]) {
    let (sim, pool) = (Sim::new(Release::V6_18), pool());
    let mut ring = ring_on(&sim, &pool);
    let [(first, first_far), (second, second_far)] = [(); 2].map(|()| adopt(&sim, &mut ring));
    let listener = ring.adopt(sim.listener(true)).unwrap();
    let op = ring.recv(first, 0, 1).unwrap();
    ring.recv(second, 0, 2).unwrap();
    ring.accept(listener, 3).unwrap();
    turn(&mut ring);
    if let Some((len, flags)) = forged {
      let flags = IoringCqeFlags::from_bits_retain(flags);
      sim.forge(Completion::new(op.pack(), len, flags));
    }
    sim.send(&second_far, b"bytes");
    let peer = sim.connect(sim_listener(&ring, listener), &peer());
    turn(&mut ring);
    (sim, pool, ring, [first_far, second_far, peer])
  }

  /// The kernel names a buffer that it does not have, or fills one with more than
  /// it holds, or brings bytes without one. So nobody knows what it has, and what
  /// lies behind that is not believed either.
  #[test]
  fn leak_after_a_completion_that_cannot_be() {
    let (_sim, _pool, mut ring, _ends) = misled(None);
    let believed = ["2<bytes", "3 accepted from Some(192.0.2.1:7)"];
    assert_eq!(events(&mut ring), believed);

    let buffer = |number: u32| IoringCqeFlags::BUFFER.bits() | number << 16;
    let more = IoringCqeFlags::MORE.bits();
    let cases = [
      (5, buffer(2) | more),
      (5, buffer(60_000)),
      (5, more),
      (5, 0),
      // More than a buffer holds.
      (4097, buffer(0) | more),
    ];
    for case in cases {
      let (sim, pool, mut ring, ends) = misled(Some(case));
      assert_eq!(events(&mut ring), NOTHING);
      assert_eq!(ring.turn(Wait::now()), Err(TurnError::Lost));
      // It lends nothing more, and is never finished.
      let (class, _) = pool.classes().next().unwrap();
      ring.recycle(pool.checkout_slot(class).unwrap());
      assert_eq!((ring.buffers().0, free(&pool)), (2, 2));
      assert_ne!(ring.finish(Duration::from_secs(1)), 0);
      drop(ring);
      // Nobody has the descriptor of the new connection.
      assert_eq!(sim.open(), ends.len() + 1);
      drop(pool);
      assert_eq!(sim.finish_orphans(), 3);
    }
  }

  /// The kernel has sent more bytes than there were. So nobody knows what it reads,
  /// and nobody gets the memory of the send.
  #[test]
  fn leak_after_a_send_that_cannot_be() {
    for count in [4, i32::MAX] {
      let (sim, mut ring) = ring(2);
      let (socket, _far) = adopt(&sim, &mut ring);
      sim.fill(ring.descriptor(socket).unwrap());
      let op = send(&mut ring, socket, vec![1; 3], 1);
      turn(&mut ring);
      sim.forge(Completion::new(op.pack(), count, IoringCqeFlags::empty()));
      assert_eq!(events(&mut ring), NOTHING);
      assert_eq!(ring.turn(Wait::now()), Err(TurnError::Lost));
      drop(ring);
      // The send, which reads its bytes now, and the ring's own poll.
      assert_eq!(sim.finish_orphans(), 2);
    }
  }

  /// The completions that are left are sound. So the connection that one of them has
  /// brought closes with the ring.
  #[test]
  fn leak_after_a_lost_completion() {
    let sim = Sim::new(Release::V6_18);
    let mut ring = Driver::new(sim.clone(), &sizes(4, 4, 4), &pool()).unwrap();
    let pool = pool();
    let (class, _) = pool.classes().next().unwrap();
    let (socket, _far) = adopt(&sim, &mut ring);
    let lease = pool.checkout_slot(class);
    ring.start(Work::Read, Some(socket), 1, lease).unwrap();
    let listener = ring.adopt(sim.listener(true)).unwrap();
    ring.accept(listener, 3).unwrap();
    turn(&mut ring);
    let peer = sim.connect(sim_listener(&ring, listener), &peer());
    turn(&mut ring);
    sim.rule(|rules| rules.no_memory = true);
    assert_eq!(ring.instance.completions().waiting(), 1);
    for number in 0_u64..127 {
      sim.forge(Completion::new(number, 0, IoringCqeFlags::MORE));
    }
    start(&mut ring, Work::Nop, None, 2);
    assert_eq!(ring.turn(Wait::now()), Err(TurnError::Lost));
    let calls = sim.calls(Call::Enter);
    assert_eq!(ring.turn(Wait::forever()), Err(TurnError::Lost));
    // The read, the ring's own poll, and the operation whose completion is lost.
    assert_eq!(ring.finish(Duration::from_secs(1)), 3);
    assert!(!sim.at_end(&peer));
    drop(ring);
    assert!(sim.at_end(&peer));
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

  /// What came before a panic is not read after it.
  #[test]
  fn leak_what_came_before_a_panic() {
    let (sim, mut ring, pool, far) = stubborn();
    sim.send(&far, b"x");
    turn(&mut ring);
    assert_eq!(ring.instance.completions().waiting(), 1);
    sim.rule(|rules| rules.panic = true);
    start(&mut ring, Work::Nop, None, 2);
    let turned = catch_unwind(AssertUnwindSafe(|| ring.turn(Wait::now())));
    assert!(turned.is_err());
    assert_eq!(events(&mut ring), NOTHING);
    drop(ring);
    drop(pool);
    // The ring's own poll.
    assert_eq!(sim.finish_orphans(), 1);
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

  /// `EBADR` from `enter` marks completions lost, refuses all later turns
  /// without entering the kernel again, never finishes cleanly, and leaks what
  /// the kernel may still touch.
  #[test]
  fn leak_after_ebadr_from_enter() {
    let (sim, mut ring, pool, _far) = stubborn();
    sim.rule(|rules| rules.no_cancel = false);
    start(&mut ring, Work::Nop, None, 2);
    let next_call = sim.calls(Call::Enter) + 1;
    sim.refuse(Call::Enter, next_call, Errno::BADR);
    assert_eq!(ring.turn(Wait::now()), Err(TurnError::Lost));
    let calls = sim.calls(Call::Enter);
    assert_eq!(ring.turn(Wait::forever()), Err(TurnError::Lost));
    assert_eq!(sim.calls(Call::Enter), calls, "asks for nothing more");
    assert_ne!(ring.finish(Duration::from_secs(1)), 0);
    drop(ring);
    assert_eq!(sim.calls(Call::Enter), calls);
    drop(pool);
    assert_eq!(sim.finish_orphans(), 2);
  }

  /// `EBADR` from `make_room` mid-batch marks completions lost and leaks held
  /// tables safely on drop.
  #[test]
  fn leak_after_ebadr_from_make_room() {
    let sim = Sim::new(Release::V6_18);
    let pool = pool();
    let (class, _) = pool.classes().next().unwrap();
    let mut ring = Driver::new(sim.clone(), &sizes(12, 4, 4), &pool).unwrap();
    let (socket, _far) = adopt(&sim, &mut ring);
    let lease = pool.checkout_slot(class);
    ring.start(Work::Read, Some(socket), 1, lease).unwrap();
    turn(&mut ring);
    for token in 2..10 {
      start(&mut ring, Work::Nop, None, token);
    }
    let next_call = sim.calls(Call::Enter) + 1;
    sim.refuse(Call::Enter, next_call, Errno::BADR);
    assert_eq!(ring.turn(Wait::now()), Err(TurnError::Lost));
    let calls = sim.calls(Call::Enter);
    assert_eq!(ring.turn(Wait::now()), Err(TurnError::Lost));
    assert_eq!(sim.calls(Call::Enter), calls);
    drop(ring);
    drop(pool);
    assert_eq!(sim.finish_orphans(), 2);
  }
}
