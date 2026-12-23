// The echo server that the others are measured against: liburing, by hand, with what
// Linux 6.1 has. It works as the one on memslab-uring does. One entry receives for as
// long as a connection lasts, into buffers that lie in a ring, and a buffer goes back
// into the ring as soon as what came in it has gone out again.
//
// echo-c <port> <core>
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <liburing.h>
#include <netinet/tcp.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <unistd.h>

enum { SIZE = 4096, BUFFERS = 1024, ENTRIES = 256, COMPLETIONS = 8192, DESCRIPTORS = 4096 };
enum { ACCEPT, RECEIVE, SEND };

static struct io_uring ring;
static struct io_uring_buf_ring *lent;
static char *memory;
static int listener;

// What has come in a buffer, and which one goes out behind it on the same connection.
static struct {
  uint32_t len, sent;
  int next;
} piece[BUFFERS];

// The connections, by their descriptors: the buffers that are still to go out.
static struct {
  int first, last;
  int over;
} peer[DESCRIPTORS];

static void fail(const char *what, int error) {
  fprintf(stderr, "%s: %s\n", what, strerror(error));
  exit(1);
}

static struct io_uring_sqe *entry(int kind, int fd) {
  struct io_uring_sqe *sqe = io_uring_get_sqe(&ring);
  if (!sqe) {
    io_uring_submit(&ring);
    sqe = io_uring_get_sqe(&ring);
    if (!sqe) fail("the queue", EBUSY);
  }
  sqe->user_data = (uint64_t)fd << 8 | kind;
  return sqe;
}

// The functions of liburing clear the number of an entry, so it is set behind them.
static void accept_more(void) {
  struct io_uring_sqe *sqe = entry(ACCEPT, listener);
  io_uring_prep_multishot_accept(sqe, listener, NULL, NULL, SOCK_CLOEXEC);
  sqe->user_data = (uint64_t)listener << 8 | ACCEPT;
}

static void receive(int fd) {
  struct io_uring_sqe *sqe = entry(RECEIVE, fd);
  io_uring_prep_recv_multishot(sqe, fd, NULL, 0, 0);
  sqe->ioprio |= IORING_RECVSEND_POLL_FIRST;
  sqe->flags |= IOSQE_BUFFER_SELECT;
  sqe->buf_group = 0;
  sqe->user_data = (uint64_t)fd << 8 | RECEIVE;
}

static void send_first(int fd) {
  int buffer = peer[fd].first;
  struct io_uring_sqe *sqe = entry(SEND, fd);
  io_uring_prep_send(sqe, fd, memory + (size_t)buffer * SIZE + piece[buffer].sent,
                     piece[buffer].len - piece[buffer].sent, MSG_NOSIGNAL);
  sqe->user_data = (uint64_t)fd << 8 | SEND;
}

static void lend(int buffer) {
  io_uring_buf_ring_add(lent, memory + (size_t)buffer * SIZE, SIZE, buffer,
                        io_uring_buf_ring_mask(BUFFERS), 0);
  io_uring_buf_ring_advance(lent, 1);
}

static void accepted(int fd) {
  int on = 1;
  if (fd >= DESCRIPTORS) fail("a connection", EMFILE);
  setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &on, sizeof on);
  peer[fd].first = peer[fd].last = -1;
  peer[fd].over = 0;
  receive(fd);
}

static void received(int fd, int buffer, uint32_t len) {
  piece[buffer].len = len;
  piece[buffer].sent = 0;
  piece[buffer].next = -1;
  if (peer[fd].first < 0) {
    peer[fd].first = peer[fd].last = buffer;
    send_first(fd);
  } else {
    piece[peer[fd].last].next = buffer;
    peer[fd].last = buffer;
  }
}

static void sent(int fd, int result) {
  int buffer = peer[fd].first;
  if (result > 0 && (piece[buffer].sent += result) < piece[buffer].len) {
    send_first(fd);
    return;
  }
  peer[fd].first = piece[buffer].next;
  lend(buffer);
  if (result <= 0) {
    while (peer[fd].first >= 0) {
      buffer = peer[fd].first;
      peer[fd].first = piece[buffer].next;
      lend(buffer);
    }
    shutdown(fd, SHUT_RDWR);
  } else if (peer[fd].first >= 0) {
    send_first(fd);
    return;
  }
  if (peer[fd].over) close(fd);
}

static void digest(struct io_uring_cqe *cqe) {
  int fd = cqe->user_data >> 8;
  switch (cqe->user_data & 0xff) {
    case ACCEPT:
      if (cqe->res >= 0) accepted(cqe->res);
      if (!(cqe->flags & IORING_CQE_F_MORE)) accept_more();
      break;
    case RECEIVE:
      if (cqe->flags & IORING_CQE_F_BUFFER) {
        received(fd, cqe->flags >> IORING_CQE_BUFFER_SHIFT, cqe->res);
      }
      if (cqe->flags & IORING_CQE_F_MORE) break;
      if (cqe->res > 0 || cqe->res == -ENOBUFS) {
        receive(fd);
      } else {
        peer[fd].over = 1;
        if (peer[fd].first < 0) close(fd);
      }
      break;
    case SEND:
      sent(fd, cqe->res);
      break;
  }
}

int main(int argc, char **argv) {
  if (argc != 3) {
    fprintf(stderr, "usage: %s <port> <core>\n", argv[0]);
    return 2;
  }
  cpu_set_t cores;
  CPU_ZERO(&cores);
  CPU_SET(atoi(argv[2]), &cores);
  if (sched_setaffinity(0, sizeof cores, &cores)) fail("the core", errno);

  struct io_uring_params params = {
      .flags = IORING_SETUP_SINGLE_ISSUER | IORING_SETUP_DEFER_TASKRUN |
               IORING_SETUP_SUBMIT_ALL | IORING_SETUP_CQSIZE,
      .cq_entries = COMPLETIONS,
  };
  int error = io_uring_queue_init_params(ENTRIES, &ring, &params);
  if (error) fail("the ring", -error);
  memory = mmap(NULL, (size_t)BUFFERS * SIZE, PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_POPULATE, -1, 0);
  if (memory == MAP_FAILED) fail("the buffers", errno);
  lent = io_uring_setup_buf_ring(&ring, BUFFERS, 0, 0, &error);
  if (!lent) fail("the ring of buffers", -error);
  for (int buffer = 0; buffer < BUFFERS; buffer++) lend(buffer);

  int on = 1;
  listener = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
  setsockopt(listener, SOL_SOCKET, SO_REUSEADDR, &on, sizeof on);
  struct sockaddr_in address = {
      .sin_family = AF_INET,
      .sin_port = htons(atoi(argv[1])),
      .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
  };
  if (bind(listener, (struct sockaddr *)&address, sizeof address)) fail("the port", errno);
  if (listen(listener, 1024)) fail("the listener", errno);
  accept_more();

  for (;;) {
    int result = io_uring_submit_and_wait(&ring, 1);
    if (result < 0 && result != -EINTR && result != -EAGAIN) fail("a turn", -result);
    struct io_uring_cqe *cqe;
    unsigned head, count = 0;
    io_uring_for_each_cqe(&ring, head, cqe) {
      digest(cqe);
      count++;
    }
    io_uring_cq_advance(&ring, count);
  }
}
