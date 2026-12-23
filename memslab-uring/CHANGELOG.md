# Changelog

## Unreleased

- The setup of an io_uring instance: its flags, its queues in shared memory, and typed errors for a kernel that is too old, lacks something, or forbids it (`SetupError`).
- The conformance suite: the same scripts run over the simulated kernel of the tests and over real kernels, and their traces are compared.
- `Ring`, sized by `RingConfig`: `adopt`, `descriptor` and `close` for sockets, `cancel`, `turn` and `next_event`, `waker`, and `finish`.
- Receiving: `Ring::accept`, `Ring::recv` and `Ring::recycle`, with the events `Accepted`, `Received` and `RecvEnded`. Bytes arrive as an `RxBuf`, a slot of the receive pool that the caller owns.
- `OsError`, the crate's own type for an error number of the system.
