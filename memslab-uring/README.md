# memslab-uring

An io_uring ring for one thread. It holds every buffer for as long as the kernel may touch it, so its whole API is safe code for the caller, and it allocates nothing after startup. The buffers come from [memslab](https://github.com/al8n/memslab)'s slab pools.

**This crate is being built, and is not published.** So far a ring accepts connections and makes them, receives and sends, closes them, can be woken from another thread, and can be finished or dropped.

## How it works

One thread owns the ring, and turns it:

1. Ask for something. The ring only notes it.
2. Call `turn`. It hands everything to the kernel, waits as long as you allow, and collects what the kernel has finished, in one system call. With `Wait::now()` and nothing to do it makes none, so a loop may spin on it.
3. Read what has happened with `next_event`.

Whatever an operation needs moves into the ring, and comes back with the operation's last event. Nothing else can reach it meanwhile.

- **Received bytes arrive in a slot of your pool.** One `recv` goes on until the connection ends, and brings an `RxBuf` each time that there is something. It is yours for as long as you want. `recycle` gives it back to the kernel, which is the fast way. Dropped, it goes back to the pool, and the kernel gets another slot.
- **TCP is the fast case.** One entry in the kernel receives for as long as the connection lasts. Any other socket, such as a Unix socket, takes an entry for each buffer, which goes along with the next `turn`. The kernel would otherwise keep silent about its end, from Linux 6.17 on.
- **A send takes your bytes and gives them back.** They lie in a lease, in a vector, or in the buffer in which they came. The ring keeps them until the kernel has read them all, however many entries that takes, and says once what became of them. A socket has one send at a time. So gather what comes meanwhile, and send it together.
- **One message goes to many connections** without a copy for each. `SlabLease::into_shared` makes its bytes read-only, and every send takes a clone.
- **When the pool has no slot left,** receives wait inside the ring, in the order in which they ran out of buffers, and go on when there is one again. Nothing is lost: the bytes stay in the sockets. `stats` shows how many wait.
- **Sizes are fixed at startup.** `RingConfig` says how many operations, sockets and receive buffers there are. At a limit the ring refuses, and gives back what it was given. The completion queue has a place for everything that can be under way, so it cannot overflow.
- **A cancelled operation still ends with an event,** and a closed socket's own event comes after those of its operations. Its descriptor closes when the kernel is done with the last of them, and not before. A descriptor number belongs to the whole process, and an entry that ran after the close could reach something else.
- **Dropping a ring** cancels everything and waits for it, for at most a second. What the kernel still uses then is leaked, never freed. `finish` lets you wait longer, or decide.
- **The pool that lends receive buffers** may be trimmed at any time: a slot that the kernel has is not free. That ends when a pool's arenas are registered with the kernel, which this crate does not do yet. Such a pool must never be trimmed.

## What it runs on

Linux 6.1 or later, on any architecture. On other systems the crate is empty, and still builds.

io_uring can be missing or forbidden on a new enough kernel too. Docker's default seccomp profile does not allow it, and an administrator can switch it off with the setting `kernel.io_uring_disabled`. A refused setup says which it is (`SetupError`), and a program then waits for its sockets in another way.

## How it is tested

The kernel stands behind a small private trait, with one method for each system call. The tests use a second kernel behind the same trait, which runs in user space over the same shared memory. So Miri and the sanitizers see every access on both sides.

A simulated kernel only knows what its author believes. So the same scripts run over the simulated kernel and over real ones, and have to see the same. CI does that on the newest releases of every longterm branch of Linux from 6.1 on, in a virtual machine, and on an ARM kernel with 64 KiB pages.

And a server and its clients exchange a million messages, with too few operations, sockets and buffers for all of them, while connections come and go. No byte may change, and after the start neither side may allocate anything. The server in that test (`tests/million.rs`) is a whole one, for whoever wants to read one.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
