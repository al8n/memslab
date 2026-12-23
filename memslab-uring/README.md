# memslab-uring

An io_uring ring for one thread. It holds every buffer for as long as the kernel may touch it, so its whole API is safe code for the caller, and it allocates nothing after startup. The buffers come from [memslab](https://github.com/al8n/memslab)'s slab pools.

**This crate is being built, and is not published.** So far it has the lowest layer: the setup of an instance, its two queues, and the tests that hold them against real kernels. The ring itself, with its operations and sockets, comes next. Then come receiving and sending.

## What it runs on

Linux 6.1 or later, on any architecture. On other systems the crate is empty, and still builds.

io_uring can be missing or forbidden on a new enough kernel too. Docker's default seccomp profile does not allow it, and an administrator can switch it off with the setting `kernel.io_uring_disabled`. A refused setup says which it is (`SetupError`), and a program then waits for its sockets in another way.

## How it is tested

The kernel stands behind a small private trait, with one method for each system call. The tests use a second kernel behind the same trait, which runs in user space over the same shared memory. So Miri and the sanitizers see every access on both sides.

A simulated kernel only knows what its author believes. So the same scripts run over the simulated kernel and over real ones, and have to see the same. CI does that on the newest releases of every longterm branch of Linux from 6.1 on, in a virtual machine, and on an ARM kernel with 64 KiB pages.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
