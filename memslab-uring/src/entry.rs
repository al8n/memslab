//! The submission entries, one function for each kind.
//!
//! Every entry starts from zero and is written whole. The queue's memory still
//! holds the entry that lay there a lap before, and a field left over from it
//! could name another connection's file.

use std::os::fd::RawFd;

use rustix::{
  event::PollFlags,
  io_uring::{
    IoringAsyncCancelFlags, IoringOp, IoringRecvFlags, IoringSqeFlags, SendFlags, SocketFlags,
    addr_or_splice_off_in_union, buf_union, io_uring_ptr, io_uring_sqe, io_uring_user_data,
    ioprio_union, len_union, off_or_addr2_union, op_flags_union,
  },
};

/// What an entry needs whatever it does: its operation, and the number that its
/// completions carry.
#[inline]
fn blank(op: IoringOp, user_data: u64) -> io_uring_sqe {
  io_uring_sqe {
    opcode: op,
    user_data: io_uring_user_data::from_u64(user_data),
    ..io_uring_sqe::default()
  }
}

/// Completes once, when `fd` is ready for one of `events`, or at once if it is
/// ready already. The kernel holds the file open until then.
#[inline]
pub(crate) fn poll(fd: RawFd, events: PollFlags, user_data: u64) -> io_uring_sqe {
  io_uring_sqe {
    fd,
    op_flags: op_flags_union {
      poll32_events: poll_mask(events),
    },
    ..blank(IoringOp::PollAdd, user_data)
  }
}

/// `events` as the 32-bit field takes them: with the two halves swapped on a
/// big-endian machine, where the field's old 16-bit form lay in its other half.
#[inline]
const fn poll_mask(events: PollFlags) -> u32 {
  // The bits have another integer type where rustix goes through libc: 16 bits
  // as well, but with a sign, which must not spread into the upper half.
  let mask: u16 = events.bits() as _;
  let mask = mask as u32;
  if cfg!(target_endian = "big") {
    mask.rotate_left(16)
  } else {
    mask
  }
}

/// Cancels the one operation whose entry carries `target`.
#[inline]
pub(crate) fn cancel(target: u64, user_data: u64) -> io_uring_sqe {
  io_uring_sqe {
    addr_or_splice_off_in: addr_or_splice_off_in_union {
      user_data: io_uring_user_data::from_u64(target),
    },
    ..blank(IoringOp::AsyncCancel, user_data)
  }
}

/// Cancels every operation of the instance.
#[inline]
pub(crate) fn cancel_all(user_data: u64) -> io_uring_sqe {
  io_uring_sqe {
    op_flags: op_flags_union {
      cancel_flags: IoringAsyncCancelFlags::ANY,
    },
    ..blank(IoringOp::AsyncCancel, user_data)
  }
}

/// Does nothing, and completes at once.
#[cfg(any(test, memslab_uring_sim))]
pub(crate) fn nop(user_data: u64) -> io_uring_sqe {
  blank(IoringOp::Nop, user_data)
}

/// Receives what the socket `fd` gets into the next buffer of `group`, and
/// completes with the number of bytes. If it `goes_on`, it does that again and
/// again, each time that the socket has something.
///
/// It waits until the socket has something, and only then takes a buffer. The
/// length stays 0: the buffer has its own, and Linux 6.1 refuses another one.
#[inline]
pub(crate) fn receive(fd: RawFd, group: u16, goes_on: bool, user_data: u64) -> io_uring_sqe {
  let recv_flags = if goes_on {
    IoringRecvFlags::MULTISHOT.union(IoringRecvFlags::POLL_FIRST)
  } else {
    IoringRecvFlags::POLL_FIRST
  };
  io_uring_sqe {
    fd,
    flags: IoringSqeFlags::BUFFER_SELECT,
    ioprio: ioprio_union { recv_flags },
    buf: buf_union { buf_group: group },
    ..blank(IoringOp::Recv, user_data)
  }
}

/// Sends up to `len` bytes from `from` on the socket `fd`. Completes with how many
/// the socket has taken, as soon as it has taken one, or with an error. No signal
/// comes if the connection is gone.
#[inline]
pub(crate) fn send(fd: RawFd, from: *const u8, len: u32, user_data: u64) -> io_uring_sqe {
  io_uring_sqe {
    fd,
    addr_or_splice_off_in: addr_or_splice_off_in_union {
      addr: io_uring_ptr::new(from.cast_mut().cast()),
    },
    len: len_union { len },
    op_flags: op_flags_union {
      send_flags: SendFlags::NOSIGNAL,
    },
    ..blank(IoringOp::Send, user_data)
  }
}

/// Connects the socket `fd` to the address that lies at `address`, `len` bytes
/// long. Completes with 0 when the connection is there.
#[inline]
pub(crate) fn connect(fd: RawFd, address: *const u8, len: u32, user_data: u64) -> io_uring_sqe {
  io_uring_sqe {
    fd,
    addr_or_splice_off_in: addr_or_splice_off_in_union {
      addr: io_uring_ptr::new(address.cast_mut().cast()),
    },
    // The kernel looks for the length where other operations have an offset.
    off_or_addr2: off_or_addr2_union { off: len as u64 },
    ..blank(IoringOp::Connect, user_data)
  }
}

/// Accepts one connection from the listener `fd`. Completes with a new
/// descriptor, which goes when the process runs another program.
///
/// The kernel writes the peer's address to `address`, as much of it as there is
/// room for. `len` says how much that is, and the kernel replaces it by the
/// whole length.
#[inline]
pub(crate) fn accept(fd: RawFd, address: *mut u8, len: *mut u32, user_data: u64) -> io_uring_sqe {
  io_uring_sqe {
    fd,
    addr_or_splice_off_in: addr_or_splice_off_in_union {
      addr: io_uring_ptr::new(address.cast()),
    },
    off_or_addr2: off_or_addr2_union {
      addr2: io_uring_ptr::new(len.cast()),
    },
    op_flags: op_flags_union {
      accept_flags: SocketFlags::CLOEXEC,
    },
    ..blank(IoringOp::Accept, user_data)
  }
}

/// Reads what the socket `fd` has, at the most `len` bytes, to `into`. It waits
/// until there is something. Completes with the number of bytes, or with 0 at
/// the end of the stream.
#[cfg(any(test, memslab_uring_sim))]
pub(crate) fn read(fd: RawFd, into: *mut u8, len: u32, user_data: u64) -> io_uring_sqe {
  io_uring_sqe {
    fd,
    addr_or_splice_off_in: addr_or_splice_off_in_union {
      addr: io_uring_ptr::new(into.cast()),
    },
    len: len_union { len },
    ..blank(IoringOp::Recv, user_data)
  }
}
