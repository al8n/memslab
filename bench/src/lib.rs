//! memslab's bench harness: one adapter per subject, and the workloads that run
//! over all of them.
//!
//! memslab's `BufPool` and `BufLease` are sealed, so the benches drive every
//! subject through `BenchPool` and `BenchLease`, which this crate defines. The
//! subjects:
//!
//! - `RetainedBufs`, the status quo: each connection owns a 16 KiB RX buffer
//!   and a 16 KiB TX buffer for its whole life, and zero-fills the RX buffer on
//!   every read;
//! - `HeapSubject`, memslab's `HeapBufPool`: one allocation per lease;
//! - `SlabSubject`, memslab's `LocalSlabPool`: a slot per lease, from the
//!   class computed once for an RX read.

use std::{hint::black_box, time::Instant};

use hdrhistogram::Histogram;
use memslab::{HeapBufPool, HeapLease, LocalSlabPool, SizeClass, SlabLease};

/// The length of each retained buffer, and the RX lease a read asks for.
pub const RX_LEN: usize = 16 * 1024;

/// The request a small POST encodes: 200 bytes.
pub const REQUEST: [u8; 200] = [b'q'; 200];

/// The response a small POST reads: 400 bytes.
pub const RESPONSE: [u8; 400] = [b'r'; 400];

/// The connections a B3 burst makes active.
pub const BURST: usize = 200;

/// Which of a connection's two buffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dir {
  /// The receive buffer.
  Rx,
  /// The transmit buffer.
  Tx,
}

/// A lease, as a bench drives it.
pub trait BenchLease {
  /// Appends `src`, as a `recv` or an encoder would.
  ///
  /// # Panics
  ///
  /// When `src` does not fit in the spare capacity.
  fn write(&mut self, src: &[u8]);

  /// The data.
  fn data(&self) -> &[u8];

  /// Drops the first `n` bytes of the data.
  ///
  /// # Panics
  ///
  /// When `n` is above the data's length.
  fn consume(&mut self, n: usize);

  /// The data, as a `Vec`.
  fn into_vec(self) -> Vec<u8>
  where
    Self: Sized;

  /// The data's first byte, for B2's copy check.
  fn data_ptr(&self) -> *const u8;
}

/// A subject: a pool, as a bench drives it.
pub trait BenchPool {
  /// The lease it hands out.
  type Lease: BenchLease;

  /// The subject's name in a bench id.
  const NAME: &'static str;

  /// A lease of at least `min_len` bytes, for the `dir` buffer of connection
  /// `conn`.
  fn take(&mut self, conn: usize, dir: Dir, min_len: usize) -> Self::Lease;

  /// Gives back a lease that `take` handed out for the same `conn` and `dir`.
  /// A pool drops it; `RetainedBufs` keeps its buffer for the connection.
  fn give(&mut self, conn: usize, dir: Dir, lease: Self::Lease);

  /// A lease for a snapshot body of `len` bytes, which B2 hands off.
  fn body(&mut self, len: usize) -> Self::Lease;

  /// The free slots of each class, smallest first; only the slab answers.
  fn free_slots(&self) -> Vec<u16> {
    Vec::new()
  }

  /// Updates `min_free` in place with the current free-slot count of each
  /// class without allocating.
  fn record_min_free(&self, _min_free: &mut [u16]) {}
}

/// The status quo: a 16 KiB RX buffer and a 16 KiB TX buffer per connection,
/// for the connection's whole life.
pub struct RetainedBufs {
  rx: Vec<Option<Vec<u8>>>,
  tx: Vec<Option<Vec<u8>>>,
}

impl RetainedBufs {
  /// The buffers of `conns` connections.
  pub fn new(conns: usize) -> Self {
    let buffers = || {
      (0..conns)
        .map(|_| Some(Vec::with_capacity(RX_LEN)))
        .collect()
    };
    Self {
      rx: buffers(),
      tx: buffers(),
    }
  }

  fn slot(&mut self, conn: usize, dir: Dir) -> &mut Option<Vec<u8>> {
    match dir {
      Dir::Rx => &mut self.rx[conn],
      Dir::Tx => &mut self.tx[conn],
    }
  }
}

/// A connection's retained buffer, lent out for one use.
pub struct RetainedLease {
  buf: Vec<u8>,
  head: usize,
}

impl BenchPool for RetainedBufs {
  type Lease = RetainedLease;

  const NAME: &'static str = "retained";

  /// The connection's buffer, or a new one if an `into_vec` carried the old
  /// one off.
  fn take(&mut self, conn: usize, dir: Dir, min_len: usize) -> RetainedLease {
    let mut buf = self
      .slot(conn, dir)
      .take()
      .unwrap_or_else(|| Vec::with_capacity(RX_LEN));
    assert!(
      min_len <= buf.capacity(),
      "a retained buffer holds {RX_LEN} bytes"
    );
    buf.clear();
    if dir == Dir::Rx {
      // The status quo zero-fills its whole read buffer before every read.
      buf.resize(buf.capacity(), 0);
      black_box(buf.as_mut_slice());
      buf.clear();
    }
    RetainedLease { buf, head: 0 }
  }

  fn give(&mut self, conn: usize, dir: Dir, lease: RetainedLease) {
    *self.slot(conn, dir) = Some(lease.buf);
  }

  /// A fresh `Vec` for the body: the status quo.
  fn body(&mut self, len: usize) -> RetainedLease {
    RetainedLease {
      buf: Vec::with_capacity(len),
      head: 0,
    }
  }
}

impl BenchLease for RetainedLease {
  fn write(&mut self, src: &[u8]) {
    assert!(
      src.len() <= self.buf.capacity() - self.buf.len(),
      "the write does not fit"
    );
    self.buf.extend_from_slice(src);
  }

  fn data(&self) -> &[u8] {
    &self.buf[self.head..]
  }

  fn consume(&mut self, n: usize) {
    assert!(
      n <= self.buf.len() - self.head,
      "consumes more than the data"
    );
    self.head += n;
    if self.head == self.buf.len() {
      self.buf.clear();
      self.head = 0;
    }
  }

  /// A copy of the data: the status quo cannot hand its buffer over, which
  /// belongs to the connection. This lease's buffer goes with it.
  fn into_vec(self) -> Vec<u8> {
    self.data().to_vec()
  }

  fn data_ptr(&self) -> *const u8 {
    self.data().as_ptr()
  }
}

/// memslab's `HeapBufPool`: one allocation per lease, freed when it is given
/// back.
pub struct HeapSubject(pub HeapBufPool);

impl BenchPool for HeapSubject {
  type Lease = HeapLease;

  const NAME: &'static str = "heap";

  fn take(&mut self, _conn: usize, _dir: Dir, min_len: usize) -> HeapLease {
    self
      .0
      .checkout(min_len)
      .expect("a checkout within the limit")
  }

  fn give(&mut self, _conn: usize, _dir: Dir, lease: HeapLease) {
    drop(lease);
  }

  fn body(&mut self, len: usize) -> HeapLease {
    self.0.checkout(len).expect("a body within the limit")
  }
}

impl BenchLease for HeapLease {
  fn write(&mut self, src: &[u8]) {
    self.extend_from_slice(src).expect("the write fits");
  }

  fn data(&self) -> &[u8] {
    HeapLease::data(self)
  }

  fn consume(&mut self, n: usize) {
    HeapLease::consume(self, n).expect("the consume is within the data");
  }

  fn into_vec(self) -> Vec<u8> {
    HeapLease::into_vec(self)
  }

  fn data_ptr(&self) -> *const u8 {
    HeapLease::data(self).as_ptr()
  }
}

/// memslab's `LocalSlabPool`: a slot per lease, and the heap for a body above
/// every class. An RX read checks out the class it computed once, as a driver
/// does.
pub struct SlabSubject {
  pool: LocalSlabPool,
  rx: SizeClass,
}

impl SlabSubject {
  /// The subject over `pool`, whose class for an RX read is computed here.
  ///
  /// # Panics
  ///
  /// When no class of `pool` holds an RX read.
  pub fn new(pool: LocalSlabPool) -> Self {
    let rx = pool.class_for(RX_LEN).expect("a class holds an RX read");
    Self { pool, rx }
  }
}

impl BenchPool for SlabSubject {
  type Lease = SlabLease;
  const NAME: &'static str = "slab";

  fn take(&mut self, _conn: usize, dir: Dir, min_len: usize) -> SlabLease {
    if dir == Dir::Rx && min_len == RX_LEN {
      return self
        .pool
        .checkout_class(self.rx)
        .expect("a checkout of the RX class");
    }
    self
      .pool
      .checkout(min_len)
      .expect("a checkout within the limit")
  }

  fn give(&mut self, _conn: usize, _dir: Dir, lease: SlabLease) {
    drop(lease);
  }

  fn body(&mut self, len: usize) -> SlabLease {
    self.pool.checkout(len).expect("a body within the limit")
  }

  fn free_slots(&self) -> Vec<u16> {
    self
      .pool
      .classes()
      .map(|(class, _)| self.pool.stats(class).map_or(0, |stats| stats.free()))
      .collect()
  }

  fn record_min_free(&self, min_free: &mut [u16]) {
    for (least, (class, _)) in min_free.iter_mut().zip(self.pool.classes()) {
      let free = self.pool.stats(class).map_or(0, |stats| stats.free());
      *least = (*least).min(free);
    }
  }
}

impl BenchLease for SlabLease {
  fn write(&mut self, src: &[u8]) {
    self.extend_from_slice(src).expect("the write fits");
  }

  fn data(&self) -> &[u8] {
    SlabLease::data(self)
  }

  fn consume(&mut self, n: usize) {
    SlabLease::consume(self, n).expect("the consume is within the data");
  }

  /// The hand-off idiom: a heap-backed lease hands its buffer over, and a
  /// slab-backed one copies, so its slot returns at once.
  fn into_vec(self) -> Vec<u8> {
    SlabLease::into_vec(self)
      .or_else(|lease| lease.to_vec())
      .expect("the copy is allocated")
  }

  fn data_ptr(&self) -> *const u8 {
    SlabLease::data(self).as_ptr()
  }
}

/// B2, a snapshot of `len` bytes: 16 KiB RX reads into one body lease, then
/// the hand-off to another thread's `Vec`. Returns the `Vec`, and whether the
/// hand-off copied the data.
pub fn snapshot<P: BenchPool>(pool: &mut P, len: usize) -> (Vec<u8>, bool) {
  let read = [b's'; RX_LEN];
  let mut body = pool.body(len);
  let mut left = len;
  while left > 0 {
    let n = left.min(RX_LEN);
    body.write(&read[..n]);
    left -= n;
  }
  let start = body.data_ptr();
  let handed_over = body.into_vec();
  let copied = handed_over.as_ptr() != start;
  (handed_over, copied)
}

/// B1, one small POST on connection `conn`: a 200-byte request encoded into a
/// TX lease and sent, then a 400-byte response read into a 16 KiB RX lease
/// and parsed. Each lease is given back once its bytes are consumed.
pub fn small_post<P: BenchPool>(pool: &mut P, conn: usize) {
  let mut tx = pool.take(conn, Dir::Tx, REQUEST.len());
  tx.write(&REQUEST);
  let sent = black_box(tx.data()).len();
  tx.consume(sent);
  pool.give(conn, Dir::Tx, tx);

  let mut rx = pool.take(conn, Dir::Rx, RX_LEN);
  rx.write(&RESPONSE);
  let parsed = black_box(rx.data()).len();
  rx.consume(parsed);
  pool.give(conn, Dir::Rx, rx);
}

/// One cycle of connections `first .. first + count`: each takes its RX and
/// TX leases, and only when all of them hold theirs does each encode, read,
/// consume and give both back. So `count` RX and `count` TX leases are out at
/// the peak.
fn cycle<P: BenchPool>(pool: &mut P, first: usize, count: usize, min_free: &mut [u16]) {
  let held: Vec<(usize, P::Lease, P::Lease)> = (first..first + count)
    .map(|conn| {
      let tx = pool.take(conn, Dir::Tx, REQUEST.len());
      let rx = pool.take(conn, Dir::Rx, RX_LEN);
      (conn, tx, rx)
    })
    .collect();
  // The peak: every lease of the cycle is out. Sampled in place only when
  // tracked, so no subject allocates inside a cycle for it.
  if !min_free.is_empty() {
    pool.record_min_free(min_free);
  }
  for (conn, mut tx, mut rx) in held {
    tx.write(&REQUEST);
    let sent = black_box(tx.data()).len();
    tx.consume(sent);
    pool.give(conn, Dir::Tx, tx);
    rx.write(&RESPONSE);
    let parsed = black_box(rx.data()).len();
    rx.consume(parsed);
    pool.give(conn, Dir::Rx, rx);
  }
}

/// One steady-state cycle of B3: connections `0 .. active` each take their
/// RX and TX leases, then use and give them back. `counts` measures it.
pub fn steady_cycle<P: BenchPool>(pool: &mut P, active: usize) {
  cycle(pool, 0, active, &mut []);
}

/// What B3 reads for one subject.
#[derive(Clone, Debug)]
pub struct Report {
  /// VmRSS after the warm-up, in KiB; `None` off Linux.
  pub rss_after_warmup: Option<u64>,
  /// VmRSS at the end of the steady state, in KiB.
  pub rss_steady: Option<u64>,
  /// VmRSS after the burst, in KiB.
  pub rss_after_burst: Option<u64>,
  /// The median steady-state cycle, in nanoseconds.
  pub p50: u64,
  /// The 99th percentile steady-state cycle, in nanoseconds.
  pub p99: u64,
  /// The 99.9th percentile steady-state cycle, in nanoseconds.
  pub p999: u64,
  /// Per class, the fewest free slots at any cycle's peak; empty for a
  /// subject without classes.
  pub min_free: Vec<u16>,
}

/// B3, a mostly idle set of `conns` connections:
///
/// - the warm-up runs one cycle on every connection, `active` at a time, so
///   each connection's retained buffers are resident;
/// - the steady state runs `cycles` cycles of `active` connections, and times
///   each;
/// - the burst runs `cycles` cycles of `BURST` connections, or of all of them
///   if there are fewer.
///
/// # Panics
///
/// When `active` is 0 or above `conns`.
pub fn idle_active<P: BenchPool>(
  pool: &mut P,
  conns: usize,
  active: usize,
  cycles: usize,
) -> Report {
  assert!(
    (1..=conns).contains(&active),
    "1 to {conns} active connections"
  );
  let mut min_free = pool.free_slots();
  let mut first = 0;
  while first < conns {
    let count = active.min(conns - first);
    cycle(pool, first, count, &mut min_free);
    first += count;
  }
  let rss_after_warmup = vm_rss_kib();

  let mut latency = Histogram::<u64>::new(3).expect("3 significant figures is a valid precision");
  for _ in 0..cycles {
    let start = Instant::now();
    cycle(pool, 0, active, &mut []);
    let nanos = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
    latency
      .record(nanos)
      .expect("auto-resizing histogram records every u64 nanosecond duration");
  }
  let rss_steady = vm_rss_kib();

  for _ in 0..cycles {
    cycle(pool, 0, BURST.min(conns), &mut min_free);
  }
  let rss_after_burst = vm_rss_kib();

  Report {
    rss_after_warmup,
    rss_steady,
    rss_after_burst,
    p50: latency.value_at_quantile(0.5),
    p99: latency.value_at_quantile(0.99),
    p999: latency.value_at_quantile(0.999),
    min_free,
  }
}

/// This process's resident set, in KiB, from `/proc/self/status`; `None`
/// where that file does not exist or does not say.
pub fn vm_rss_kib() -> Option<u64> {
  let status = std::fs::read_to_string("/proc/self/status").ok()?;
  let line = status
    .lines()
    .find_map(|line| line.strip_prefix("VmRSS:"))?;
  line.trim().strip_suffix("kB")?.trim().parse().ok()
}
