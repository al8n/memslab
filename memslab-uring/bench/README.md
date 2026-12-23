# The ring against others

An echo server on one core, once on memslab-uring, once in C on liburing, and once on each of tokio-uring, monoio, glommio and compio. The same client talks to each of them.

```sh
cd memslab-uring/bench
# The C code of glommio 0.9 needs the flag with newer kernel headers.
CFLAGS="-include linux/openat2.h" cargo build --release --features runtimes
cc -O3 -o target/echo-c c/echo.c -luring
servers="c=target/echo-c memslab=target/release/echo-memslab
  tokio-uring=target/release/echo-tokio-uring monoio=target/release/echo-monoio
  glommio=target/release/echo-glommio compio=target/release/echo-compio"
./count.py $servers
./run.py --server-core 2 --client-cores 3,4,5 $servers
```

**`count.py`** counts, for a message, the instructions of each server and its calls of `io_uring_enter`. The numbers do not depend on the machine, or on what else it does. They leave out what the kernel takes, which is most of the time of an echo.

**`run.py`** measures how many messages a server answers in a second, and how long one takes. All of the rest is about that.

**The client** has many connections. Each sends a message, waits until all of it is back, and sends the next one. So the more messages a server answers, the more it gets, until its core is busy. The client uses epoll, and must have more cores than it needs: if the server's core is idle at times, the numbers say something about the client.

**The servers in C and on memslab-uring work in the same way:** one entry receives for the whole life of a connection, into a pool of buffers, and what came in a buffer is sent from there. The four runtimes are used as their own examples use them: a task and a buffer for each connection.

**How to get times that mean something:**
- a real machine, with nothing else on it, and a fixed clock rate;
- all cores that take part on one socket, and none of them two halves of one;
- at least four rounds of five seconds. The last column shows how far the rounds were apart. A difference that is smaller than that is none.

GitHub's runners are none of this. `uring-bench.yml` runs there. What it counts holds anywhere, and its times are a hint at best.
