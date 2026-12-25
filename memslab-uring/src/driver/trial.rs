//! The operations that only the tests start.
//!
//! They try the table, the queues, the cancels and the closes without a pool: a
//! `NOP`, a poll that can go on after each time, and a single read into a lease.
//! Each completion of theirs is an event of its own, so that a test sees what
//! became of each entry.

use memslab::BufLease;

use super::*;
use crate::list::NONE;

impl<K: Kernel> Driver<K> {
  /// Asks for a trial, on `socket` unless it needs none. The next turn hands it
  /// to the kernel. A refusal gives the lease back.
  pub(crate) fn start(
    &mut self,
    work: Work,
    socket: Option<Key>,
    token: u64,
    lease: Option<SlabLease>,
  ) -> Result<Key, (SubmitError, Option<SlabLease>)> {
    self.work(|ring| {
      let (index, of_socket) = match socket {
        None => (NONE, None),
        Some(socket) => match ring.sockets.ops_of(socket) {
          Some(list) => (socket.index(), Some(list)),
          None => return Err((SubmitError::UnknownSocket, lease)),
        },
      };
      match ring.ops.start(work, index, of_socket, token) {
        Some(op) => {
          ring.ops.give(op.index(), lease);
          Ok(op)
        }
        None => Err((SubmitError::Full, lease)),
      }
    })
  }

  /// The entry of the trial at `index`. `fd` is its socket's.
  pub(super) fn entry_of_trial(
    &mut self,
    index: u32,
    fd: Option<RawFd>,
    number: u64,
  ) -> Option<io_uring_sqe> {
    let op = self.ops.at_mut(index)?;
    match op.work() {
      Work::Nop => Some(entry::nop(number)),
      Work::Poll { events, .. } => Some(entry::poll(fd?, events, number)),
      Work::Read => {
        let lease = op.lease_mut().filter(|lease| lease.is_empty())?;
        let len = u32::try_from(lease.capacity()).ok()?;
        Some(entry::read(fd?, lease.as_mut_ptr(), len, number))
      }
      Work::Recv { .. } | Work::Accept { .. } | Work::Connect | Work::Send => None,
    }
  }

  /// Finds out what the completion of the trial at `index` means.
  pub(super) fn digest_trial(
    &mut self,
    index: u32,
    marked: bool,
    outcome: Result<u32, Errno>,
  ) -> Option<Happened> {
    let trial = self.ops.at(index)?;
    let (op, token) = (trial.key(), trial.token());
    let standing = matches!(trial.work(), Work::Poll { standing: true, .. });
    if let (true, false, Ok(result)) = (standing, marked, outcome) {
      self.ops.go_on(index);
      return Some(Happened::Went { op, token, result });
    }
    self.end_trial(index, outcome)
  }

  /// The last event of a trial.
  pub(super) fn end_trial(&mut self, index: u32, outcome: Result<u32, Errno>) -> Option<Happened> {
    let op = self.ops.at(index)?.key();
    let over = self.release(index)?;
    let (mut result, mut lease) = (outcome, over.lease);
    if let (Work::Read, Some(lease), Ok(len)) = (over.work, &mut lease, outcome) {
      // SAFETY: the lease was empty when its entry was written, so its spare
      // room starts where the kernel has written. The kernel reports how many
      // bytes that were. A length beyond the lease is refused.
      let committed = unsafe { BufLease::commit(lease, len as usize) };
      if committed.is_err() {
        // Nobody gets a length without its bytes.
        self.strays = self.strays.saturating_add(1);
        result = Err(Errno::IO);
      }
    }
    Some(Happened::Ended {
      op,
      token: over.token,
      result,
      lease,
    })
  }
}
