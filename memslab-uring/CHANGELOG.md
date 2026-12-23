# Changelog

## Unreleased

- The setup of an io_uring instance: its flags, its queues in shared memory, and typed errors for a kernel that is too old, lacks something, or forbids it (`SetupError`).
- The conformance suite: the same scripts run over the simulated kernel of the tests and over real kernels, and their traces are compared.
- `Ring`, sized by `RingConfig`: `adopt`, `descriptor` and `close` for sockets, `cancel`, `turn` and `next_event`, `waker`, and `finish`.
- Receiving: `Ring::accept`, `Ring::recv` and `Ring::recycle`, with the events `Accepted`, `Received` and `RecvEnded`. Bytes arrive as an `RxBuf`, a slot of the receive pool that the caller owns.
- Sending: `Ring::send` and `Ring::connect`, with the events `Sent` and `Connected`, and `Ring::shutdown`. A `TxBuf` is what can be sent: a lease, one of the readers of a shared lease, a received buffer, or a vector.
- `OsError`, the crate's own type for an error number of the system.
