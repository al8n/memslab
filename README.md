<div align="center">
<h1>memslab</h1>
</div>
<div align="center">

A core-local buffer pool for thread-per-core I/O: a connection holds a buffer only while it has bytes in flight.

[<img alt="github" src="https://img.shields.io/badge/github-al8n/memslab-8da0cb?style=for-the-badge&logo=Github" height="22">][Github-url]
<img alt="LoC" src="https://img.shields.io/endpoint?url=https%3A%2F%2Fgist.githubusercontent.com%2Fal8n%2F327b2a8aef9003246e45c6e47fe63937%2Fraw%2Fmemslab" height="22">
[<img alt="Build" src="https://img.shields.io/github/actions/workflow/status/al8n/memslab/ci.yml?logo=Github-Actions&style=for-the-badge" height="22">][CI-url]
[<img alt="codecov" src="https://img.shields.io/codecov/c/gh/al8n/memslab?style=for-the-badge&logo=codecov" height="22">][codecov-url]

[<img alt="docs.rs" src="https://img.shields.io/badge/docs.rs-memslab-66c2a5?style=for-the-badge&labelColor=555555&logo=data:image/svg+xml;base64,PHN2ZyByb2xlPSJpbWciIHhtbG5zPSJodHRwOi8vd3d3LnczLm9yZy8yMDAwL3N2ZyIgdmlld0JveD0iMCAwIDUxMiA1MTIiPjxwYXRoIGZpbGw9IiNmNWY1ZjUiIGQ9Ik00ODguNiAyNTAuMkwzOTIgMjE0VjEwNS41YzAtMTUtOS4zLTI4LjQtMjMuNC0zMy43bC0xMDAtMzcuNWMtOC4xLTMuMS0xNy4xLTMuMS0yNS4zIDBsLTEwMCAzNy41Yy0xNC4xIDUuMy0yMy40IDE4LjctMjMuNCAzMy43VjIxNGwtOTYuNiAzNi4yQzkuMyAyNTUuNSAwIDI2OC45IDAgMjgzLjlWMzk0YzAgMTMuNiA3LjcgMjYuMSAxOS45IDMyLjJsMTAwIDUwYzEwLjEgNS4xIDIyLjEgNS4xIDMyLjIgMGwxMDMuOS01MiAxMDMuOSA1MmMxMC4xIDUuMSAyMi4xIDUuMSAzMi4yIDBsMTAwLTUwYzEyLjItNi4xIDE5LjktMTguNiAxOS45LTMyLjJWMjgzLjljMC0xNS05LjMtMjguNC0yMy40LTMzLjd6TTM1OCAyMTQuOGwtODUgMzEuOXYtNjguMmw4NS0zN3Y3My4zek0xNTQgMTA0LjFsMTAyLTM4LjIgMTAyIDM4LjJ2LjZsLTEwMiA0MS40LTEwMiA0MS40di0uNnptODQgMjkxLjFsLTg1IDQyLjV2LTc5LjFsODUtMzguOHY3NS40em0wLTExMmwtMTAyIDQxLjQtMTAyLTQxLjR2LS42bDEwMiAzOC4yIDEwMiAzOC4ydi42em0yNDAgMTEybC04NSA0Mi41di03OS4xbDg1LTM4Ljh2NzUuNHptMC0xMTJsLTEwMiA0MS40LTEwMiA0MS40di0uNmwxMDIgMzguMiAxMDIgMzguMnYuNnoiPjwvcGF0aD48L3N2Zz4K" height="20">][doc-url]
[<img alt="crates.io" src="https://img.shields.io/crates/v/memslab?style=for-the-badge&logo=data:image/svg+xml;base64,PD94bWwgdmVyc2lvbj0iMS4wIiBlbmNvZGluZz0iaXNvLTg4NTktMSI/Pg0KPCEtLSBHZW5lcmF0b3I6IEFkb2JlIElsbHVzdHJhdG9yIDE5LjAuMCwgU1ZHIEV4cG9ydCBQbHVnLUluIC4gU1ZHIFZlcnNpb246IDYuMDAgQnVpbGQgMCkgIC0tPg0KPHN2ZyB2ZXJzaW9uPSIxLjEiIGlkPSJMYXllcl8xIiB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHhtbG5zOnhsaW5rPSJodHRwOi8vd3d3LnczLm9yZy8xOTk5L3hsaW5rIiB4PSIwcHgiIHk9IjBweCINCgkgdmlld0JveD0iMCAwIDUxMiA1MTIiIHhtbDpzcGFjZT0icHJlc2VydmUiPg0KPGc+DQoJPGc+DQoJCTxwYXRoIGQ9Ik0yNTYsMEwzMS41MjgsMTEyLjIzNnYyODcuNTI4TDI1Niw1MTJsMjI0LjQ3Mi0xMTIuMjM2VjExMi4yMzZMMjU2LDB6IE0yMzQuMjc3LDQ1Mi41NjRMNzQuOTc0LDM3Mi45MTNWMTYwLjgxDQoJCQlsMTU5LjMwMyw3OS42NTFWNDUyLjU2NHogTTEwMS44MjYsMTI1LjY2MkwyNTYsNDguNTc2bDE1NC4xNzQsNzcuMDg3TDI1NiwyMDIuNzQ5TDEwMS44MjYsMTI1LjY2MnogTTQzNy4wMjYsMzcyLjkxMw0KCQkJbC0xNTkuMzAzLDc5LjY1MVYyNDAuNDYxbDE1OS4zMDMtNzkuNjUxVjM3Mi45MTN6IiBmaWxsPSIjRkZGIi8+DQoJPC9nPg0KPC9nPg0KPGc+DQo8L2c+DQo8Zz4NCjwvZz4NCjxnPg0KPC9nPg0KPGc+DQo8L2c+DQo8Zz4NCjwvZz4NCjxnPg0KPC9nPg0KPGc+DQo8L2c+DQo8Zz4NCjwvZz4NCjxnPg0KPC9nPg0KPGc+DQo8L2c+DQo8Zz4NCjwvZz4NCjxnPg0KPC9nPg0KPGc+DQo8L2c+DQo8Zz4NCjwvZz4NCjxnPg0KPC9nPg0KPC9zdmc+DQo=" height="22">][crates-url]
[<img alt="crates.io" src="https://img.shields.io/crates/d/memslab?color=critical&logo=data:image/svg+xml;base64,PD94bWwgdmVyc2lvbj0iMS4wIiBzdGFuZGFsb25lPSJubyI/PjwhRE9DVFlQRSBzdmcgUFVCTElDICItLy9XM0MvL0RURCBTVkcgMS4xLy9FTiIgImh0dHA6Ly93d3cudzMub3JnL0dyYXBoaWNzL1NWRy8xLjEvRFREL3N2ZzExLmR0ZCI+PHN2ZyB0PSIxNjQ1MTE3MzMyOTU5IiBjbGFzcz0iaWNvbiIgdmlld0JveD0iMCAwIDEwMjQgMTAyNCIgdmVyc2lvbj0iMS4xIiB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHAtaWQ9IjM0MjEiIGRhdGEtc3BtLWFuY2hvci1pZD0iYTMxM3guNzc4MTA2OS4wLmkzIiB3aWR0aD0iNDgiIGhlaWdodD0iNDgiIHhtbG5zOnhsaW5rPSJodHRwOi8vd3d3LnczLm9yZy8xOTk5L3hsaW5rIj48ZGVmcz48c3R5bGUgdHlwZT0idGV4dC9jc3MiPjwvc3R5bGU+PC9kZWZzPjxwYXRoIGQ9Ik00NjkuMzEyIDU3MC4yNHYtMjU2aDg1LjM3NnYyNTZoMTI4TDUxMiA3NTYuMjg4IDM0MS4zMTIgNTcwLjI0aDEyOHpNMTAyNCA2NDAuMTI4QzEwMjQgNzgyLjkxMiA5MTkuODcyIDg5NiA3ODcuNjQ4IDg5NmgtNTEyQzEyMy45MDQgODk2IDAgNzYxLjYgMCA1OTcuNTA0IDAgNDUxLjk2OCA5NC42NTYgMzMxLjUyIDIyNi40MzIgMzAyLjk3NiAyODQuMTYgMTk1LjQ1NiAzOTEuODA4IDEyOCA1MTIgMTI4YzE1Mi4zMiAwIDI4Mi4xMTIgMTA4LjQxNiAzMjMuMzkyIDI2MS4xMkM5NDEuODg4IDQxMy40NCAxMDI0IDUxOS4wNCAxMDI0IDY0MC4xOTJ6IG0tMjU5LjItMjA1LjMxMmMtMjQuNDQ4LTEyOS4wMjQtMTI4Ljg5Ni0yMjIuNzItMjUyLjgtMjIyLjcyLTk3LjI4IDAtMTgzLjA0IDU3LjM0NC0yMjQuNjQgMTQ3LjQ1NmwtOS4yOCAyMC4yMjQtMjAuOTI4IDIuOTQ0Yy0xMDMuMzYgMTQuNC0xNzguMzY4IDEwNC4zMi0xNzguMzY4IDIxNC43MiAwIDExNy45NTIgODguODMyIDIxNC40IDE5Ni45MjggMjE0LjRoNTEyYzg4LjMyIDAgMTU3LjUwNC03NS4xMzYgMTU3LjUwNC0xNzEuNzEyIDAtODguMDY0LTY1LjkyLTE2NC45MjgtMTQ0Ljk2LTE3MS43NzZsLTI5LjUwNC0yLjU2LTUuODg4LTMwLjk3NnoiIGZpbGw9IiNmZmZmZmYiIHAtaWQ9IjM0MjIiIGRhdGEtc3BtLWFuY2hvci1pZD0iYTMxM3guNzc4MTA2OS4wLmkwIiBjbGFzcz0iIj48L3BhdGg+PC9zdmc+&style=for-the-badge" height="22">][crates-url]
<img alt="license" src="https://img.shields.io/badge/License-Apache%202.0/MIT-blue.svg?style=for-the-badge&fontColor=white&logoColor=f5c076&logo=data:image/svg+xml;base64,PCFET0NUWVBFIHN2ZyBQVUJMSUMgIi0vL1czQy8vRFREIFNWRyAxLjEvL0VOIiAiaHR0cDovL3d3dy53My5vcmcvR3JhcGhpY3MvU1ZHLzEuMS9EVEQvc3ZnMTEuZHRkIj4KDTwhLS0gVXBsb2FkZWQgdG86IFNWRyBSZXBvLCB3d3cuc3ZncmVwby5jb20sIFRyYW5zZm9ybWVkIGJ5OiBTVkcgUmVwbyBNaXhlciBUb29scyAtLT4KPHN2ZyBmaWxsPSIjZmZmZmZmIiBoZWlnaHQ9IjgwMHB4IiB3aWR0aD0iODAwcHgiIHZlcnNpb249IjEuMSIgaWQ9IkNhcGFfMSIgeG1sbnM9Imh0dHA6Ly93d3cudzMub3JnLzIwMDAvc3ZnIiB4bWxuczp4bGluaz0iaHR0cDovL3d3dy53My5vcmcvMTk5OS94bGluayIgdmlld0JveD0iMCAwIDI3Ni43MTUgMjc2LjcxNSIgeG1sOnNwYWNlPSJwcmVzZXJ2ZSIgc3Ryb2tlPSIjZmZmZmZmIj4KDTxnIGlkPSJTVkdSZXBvX2JnQ2FycmllciIgc3Ryb2tlLXdpZHRoPSIwIi8+Cg08ZyBpZD0iU1ZHUmVwb190cmFjZXJDYXJyaWVyIiBzdHJva2UtbGluZWNhcD0icm91bmQiIHN0cm9rZS1saW5lam9pbj0icm91bmQiLz4KDTxnIGlkPSJTVkdSZXBvX2ljb25DYXJyaWVyIj4gPGc+IDxwYXRoIGQ9Ik0xMzguMzU3LDBDNjIuMDY2LDAsMCw2Mi4wNjYsMCwxMzguMzU3czYyLjA2NiwxMzguMzU3LDEzOC4zNTcsMTM4LjM1N3MxMzguMzU3LTYyLjA2NiwxMzguMzU3LTEzOC4zNTcgUzIxNC42NDgsMCwxMzguMzU3LDB6IE0xMzguMzU3LDI1OC43MTVDNzEuOTkyLDI1OC43MTUsMTgsMjA0LjcyMywxOCwxMzguMzU3UzcxLjk5MiwxOCwxMzguMzU3LDE4IHMxMjAuMzU3LDUzLjk5MiwxMjAuMzU3LDEyMC4zNTdTMjA0LjcyMywyNTguNzE1LDEzOC4zNTcsMjU4LjcxNXoiLz4gPHBhdGggZD0iTTE5NC43OTgsMTYwLjkwM2MtNC4xODgtMi42NzctOS43NTMtMS40NTQtMTIuNDMyLDIuNzMyYy04LjY5NCwxMy41OTMtMjMuNTAzLDIxLjcwOC0zOS42MTQsMjEuNzA4IGMtMjUuOTA4LDAtNDYuOTg1LTIxLjA3OC00Ni45ODUtNDYuOTg2czIxLjA3Ny00Ni45ODYsNDYuOTg1LTQ2Ljk4NmMxNS42MzMsMCwzMC4yLDcuNzQ3LDM4Ljk2OCwyMC43MjMgYzIuNzgyLDQuMTE3LDguMzc1LDUuMjAxLDEyLjQ5NiwyLjQxOGM0LjExOC0yLjc4Miw1LjIwMS04LjM3NywyLjQxOC0xMi40OTZjLTEyLjExOC0xNy45MzctMzIuMjYyLTI4LjY0NS01My44ODItMjguNjQ1IGMtMzUuODMzLDAtNjQuOTg1LDI5LjE1Mi02NC45ODUsNjQuOTg2czI5LjE1Miw2NC45ODYsNjQuOTg1LDY0Ljk4NmMyMi4yODEsMCw0Mi43NTktMTEuMjE4LDU0Ljc3OC0zMC4wMDkgQzIwMC4yMDgsMTY5LjE0NywxOTguOTg1LDE2My41ODIsMTk0Ljc5OCwxNjAuOTAzeiIvPiA8L2c+IDwvZz4KDTwvc3ZnPg==" height="22">

[<img alt="Discord" src="https://img.shields.io/discord/835936528140206122?style=for-the-badge&logo=discord&logoColor=white&label=Discord&color=7289da" height="22">][discord]

</div>

## Why

A network driver that keeps a buffer per connection pays for it whether the connection is busy or idle: a 16 KiB read buffer, often zero-filled before every read, and a write buffer that keeps its high-water mark. With memslab, a connection takes a buffer only while it has bytes in flight. It checks one out when its socket is readable or when it has output to flush, and returns it when the bytes drain. A pool belongs to one core and serves every connection on that core, so resident memory follows the peak of concurrent use, not the number of connections. Leases hand out their spare capacity as `MaybeUninit<u8>`, so nothing is zero-filled unless a pool is asked to wipe what its leases committed.

## Status

0.0.0 holds:

- `LocalSlabPool` and `SlabLease`: the slab pool. Each size class is one page-aligned arena of fixed-size slots, with a `u16` free list, and a lease returns its slot when it drops. A request no class holds, or a class with no free slot, goes to the heap under the pool's `HeapFallback`. A pool and its leases are neither `Send` nor `Sync`: a pool belongs to one core.
- `HeapBufPool` and `HeapLease`: one heap allocation per checkout. It is the baseline the slab pool is measured against, and the pool for work-stealing runtimes, whose futures need `Send` buffers.
- `ScratchSlab`, `ScratchGuard`, `ScratchScope` and `ScratchBusy`: a reusable per-worker scratch buffer, zeroed once at construction, with bump scopes, dynamic shared borrows and an optional high-water wipe, written in safe code.
- `LocalVecCache`, `VecCacheConfig`, `Recycled`, `VecCacheStats`, `VecCacheError` and `InFlightVec`: a fixed-budget, thread-local LIFO cache of pre-reserved `Vec<u8>` buffers and its leak-on-drop in-flight holder, written in safe code.
- The configuration: `PoolConfig`, `ClassSpec` and `HeapFallback`, and `ResolvedConfig`, which `PoolConfig::resolve` checks once; `SizeClass`, `SlotId`, `ClassStats` and `Trimmed`.
- The sealed traits `BufPool` and `BufLease`, which every pool and lease of the crate implements.
- The errors `CheckoutError`, `LeaseError`, `FillError`, `RelocateError`, `BuildError`, `ScratchBusy` and `VecCacheError`, and their payloads.
- The constants `MIN_POOLED_LEN`, `DEFAULT_MAX_HEAP_LEN`, `DEFAULT_SLOT_ALIGN`, `MAX_CLASSES` and `MAX_SLOTS`.

## Examples

The heap pool:

```rust
use memslab::HeapBufPool;

fn main() -> Result<(), Box<dyn std::error::Error>> {
  let pool = HeapBufPool::new();
  let mut lease = pool.checkout(1024)?;

  // Bytes in hand are copied into the spare capacity.
  lease.extend_from_slice(b"GET / HTTP/1.1\r\n")?;
  assert_eq!(lease.data(), b"GET / HTTP/1.1\r\n");

  // What a parser has read is dropped by moving the window's head: no byte
  // moves.
  lease.consume(4)?;
  assert_eq!(lease.data(), b"/ HTTP/1.1\r\n");

  // An encoder writes into the spare capacity, `&mut [MaybeUninit<u8>]`, and
  // returns the prefix it initialized. `fill_with` appends that prefix, with
  // no `unsafe`.
  let appended = lease.fill_with(|spare| {
    Ok::<_, std::convert::Infallible>(spare[..6].write_copy_of_slice(b"Host: "))
  })?;
  assert_eq!(appended, 6);
  assert_eq!(lease.data(), b"/ HTTP/1.1\r\nHost: ");
  Ok(())
}
```

The slab pool, and the hand-off of a lease's data to another thread:

```rust
use memslab::{LocalSlabPool, PoolConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
  // The default classes: slots of 4, 16, 64 and 256 KiB, one arena each.
  let pool = LocalSlabPool::new(PoolConfig::new())?;
  let mut lease = pool.checkout(1024)?;
  assert_eq!(lease.capacity(), 4096);

  lease.extend_from_slice(b"HTTP/1.1 200 OK\r\n")?;
  lease.consume(9)?;
  assert_eq!(lease.data(), b"200 OK\r\n");

  let appended = lease.fill_with(|spare| {
    Ok::<_, std::convert::Infallible>(spare[..4].write_copy_of_slice(b"body"))
  })?;
  assert_eq!(appended, 4);

  // A heap-backed lease hands its buffer over with no copy; a slab lease
  // copies its data, and its slot returns to the pool at once.
  let owned = lease.into_vec().or_else(|lease| lease.to_vec())?;
  assert_eq!(owned, b"200 OK\r\nbody");
  Ok(())
}
```

A pool with a fixed budget, and what to do after a burst:

```rust
use memslab::{ClassSpec, HeapFallback, LocalSlabPool, PoolConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
  let config = PoolConfig::new()
    .with_classes(&[ClassSpec::new(16 << 10, 64)])
    .with_heap_fallback(HeapFallback::Never)
    .with_prefault(true)
    .resolve()?;
  // Every byte the pool will take is known before it is built.
  assert!(config.footprint() >= 64 * (16 << 10));
  let pool = LocalSlabPool::from_resolved(&config)?;

  // A slot or nothing: an empty class is a limit that the caller sees.
  let (class, _) = pool.classes().next().expect("the pool has one class");
  let burst: Vec<_> = std::iter::from_fn(|| pool.checkout_slot(class)).collect();
  assert_eq!(burst.len(), 64);
  drop(burst);

  // After a burst, the memory of all free slots but 8 goes back to the system:
  // that of 56 slots here, or of none where the arenas are the allocator's.
  // The slots stay free.
  let trimmed = pool.trim(8);
  assert!(matches!(trimmed.slots(), 0 | 56));
  assert_eq!(pool.stats(class).map(|stats| stats.free()), Some(64));
  Ok(())
}
```

The per-worker scratch buffer, bump scopes and dynamic borrow:

```rust
use memslab::{ScratchBusy, ScratchSlab};

fn main() -> Result<(), Box<dyn std::error::Error>> {
  let mut scratch = ScratchSlab::new(4096)?.with_wipe(true);

  // Exclusive bump scopes hand out disjoint slices and track the high-water
  // mark; the next exclusive access or drop wipes `[0, mark)`.
  {
    let mut scope = scratch.scope();
    let head = scope.take(16).expect("16 bytes fit");
    head.copy_from_slice(b"0123456789abcdef");
    assert_eq!(scope.remaining(), 4080);
  }

  // Dynamic borrows hand out a `ScratchGuard` for shared callers, and refuse
  // a second concurrent borrow with `ScratchBusy`.
  let mut guard = scratch.try_borrow()?;
  assert_eq!(scratch.try_borrow().unwrap_err(), ScratchBusy);
  let mut inner = guard.scope();
  let piece = inner.take(8).expect("8 bytes fit");
  assert_eq!(piece, [0; 8]);
  Ok(())
}
```

The fixed-budget `LocalVecCache` and `InFlightVec` holder:

```rust
use memslab::{InFlightVec, LocalVecCache, Recycled, VecCacheConfig};

fn main() -> Result<(), Box<dyn std::error::Error>> {
  let cfg = VecCacheConfig::new(4, 1024).with_max_capacity(2048);
  let cache = LocalVecCache::new(cfg)?;

  let mut out = cache.take().expect("cache has 4 buffers");
  out.extend_from_slice(b"frame payload");

  // Hold the buffer across an asynchronous operation; `complete` returns the
  // same `Vec<u8>` once the operation finishes so the cache never loses a slot.
  let in_flight = InFlightVec::new(out);
  assert_eq!(in_flight.len(), 13);
  assert!(!in_flight.is_empty());
  let ptr = in_flight.as_ptr();

  let done = in_flight.complete();
  assert_eq!(done.as_ptr(), ptr);
  assert_eq!(cache.recycle(done), Recycled::Cached);
  assert_eq!(cache.stats().cached(), 4);
  Ok(())
}
```

## Feature tiers

| Item | No features | `alloc` | `std` |
|---|---|---|---|
| `BufPool`, `BufLease` | ✓ | ✓ | ✓ |
| Core errors and their payloads | ✓ | ✓ | ✓ |
| `MIN_POOLED_LEN`, `DEFAULT_MAX_HEAP_LEN`, `DEFAULT_SLOT_ALIGN`, `MAX_CLASSES`, `MAX_SLOTS` | ✓ | ✓ | ✓ |
| `PoolConfig`, `ResolvedConfig`, `ClassSpec`, `HeapFallback`, `SizeClass`, `SlotId` | ✓ | ✓ | ✓ |
| `HeapBufPool`, `HeapLease` | | ✓ | ✓ |
| `LocalSlabPool`, `SlabLease`, `ClassStats`, `Trimmed`, `ResolvedConfig::footprint` | | ✓ | ✓ |
| Arenas that the pool maps itself, and so `trim` and `with_lock` | | | on Linux |
| `ScratchSlab`, `ScratchGuard`, `ScratchScope`, `ScratchBusy` | | ✓ | ✓ |
| `LocalVecCache`, `VecCacheConfig`, `Recycled`, `VecCacheStats`, `VecCacheError`, `InFlightVec` | | ✓ | ✓ |

`std` is the default. `std` and `alloc` are independent: `alloc` alone gives both pools without the standard library. A configuration resolves in every tier; only `std` on Unix asks the host for its page size, and every other build takes it as 4096.

## Where the arenas come from

With `std` on Linux a slab pool maps each arena itself, as private anonymous memory. Everywhere else, and under miri, the global allocator gives it. A mapped arena can do three things more:

- One page without access lies behind it, so an access that runs past its end faults at once.
- `trim` gives the memory of free slots back to the system after a burst. The system takes whole pages, and a page goes back only when every slot that touches it is free. On other arenas `trim` does nothing.
- `PoolConfig::with_lock` keeps it in memory. The process's limit is `RLIMIT_MEMLOCK`, by default 8 MiB, and going past it is an error that says how much was needed and how much is allowed. Where arenas are not mapped, asking for a lock is an error too.

`PoolConfig::with_prefault` touches every page while the pool is built, and `ResolvedConfig::footprint` is every byte the pool will take. Both work with every kind of arena.

## The page size

A slab pool aligns each arena to the host's page. With `std` on Unix, ESP-IDF aside, memslab asks rustix, and turns on rustix's `use-libc-auxv` feature, so `page_size()` is one call to libc's `sysconf`, which cannot panic. Cargo unifies features across a build, so every other rustix user in the same binary then reads its auxv values through libc's `getauxval` too.

## Unsafe code and its gates

The crate root denies `unsafe_code`, and only the seven modules that `ci/unsafe_allowlist.txt` lists may lower it, which `ci/unsafe_check.py` enforces: `traits`, `heap`, `slab::mapped`, `slab::allocated`, `slab::arena`, `slab::lease`, and `sanitize`, which exists only under the cfgs of CI's memory tools. Every `unsafe` block holds one operation, under a `// SAFETY:` comment that names its row of the design's unsafe inventory and the invariant it uses.

CI runs every test under miri (Stacked and Tree Borrows, on x86_64, i686 and s390x), AddressSanitizer with free slab slots poisoned, LeakSanitizer, MemorySanitizer and valgrind. It checks the slab pool and the configuration against reference models with property tests, counts every allocation the pools make, compares what `trim` gives back with the kernel's own page map, fuzzes both pools and the configuration, and runs the paths that leak by design, such as a forgotten lease, in steps of their own. It also links a `#[no_panic]` shim of each heap and slab operation in a release build, building a slab pool's arenas included. The one edge left unshimmed is the `Rc::new` that holds a slab pool's arenas, whose allocation failure aborts. Each memory gate is proven to bite by a canary: a deliberate defect behind a cfg that no shipped build sets, which the gate must report. The canaries are an over-read, an uninitialized commit, a read into a neighbouring slot, one slot leased twice, and a read of a slot after its return.

A memory tool takes mapped memory for initialized, and sees no bound behind it. If you run one over code that uses a slab pool, let the pool tell it better: build with `--cfg memslab_asan_poison` for AddressSanitizer, `--cfg memslab_msan` for MemorySanitizer, or `--cfg memslab_memcheck` for Valgrind's memcheck on x86_64. `--cfg memslab_heap_arenas` takes the arenas from the global allocator on Linux too.

## MSRV

Rust 1.95.

#### License

`memslab` is dual-licensed under the MIT license and the Apache License (Version 2.0).

See [LICENSE-APACHE](LICENSE-APACHE), [LICENSE-MIT](LICENSE-MIT) for details.

Copyright (c) 2026 Al Liu.

[Github-url]: https://github.com/al8n/memslab/
[CI-url]: https://github.com/al8n/memslab/actions/workflows/ci.yml
[doc-url]: https://docs.rs/memslab
[crates-url]: https://crates.io/crates/memslab
[codecov-url]: https://app.codecov.io/gh/al8n/memslab/
[discord]: https://discord.gg/PwzU6zVzy5
