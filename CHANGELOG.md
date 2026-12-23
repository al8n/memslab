# Changelog

## [0.0.0] - unreleased

### Added

- `HeapBufPool` and `HeapLease`, behind `alloc` or `std`: a pool that makes one heap allocation per checkout, and its lease, a byte window over that buffer. The lease reads and writes through `data`, `data_mut`, `spare_mut`, `commit`, `fill_with` and `extend_from_slice`; moves its window with `consume`, `compact` and `clear`; grows through `relocate`; and hands its data over with `into_vec`. A pool can wipe what its leases committed when they are returned.
- The sealed traits `BufPool` and `BufLease`, which every pool and lease of the crate implements.
- The errors `CheckoutError`, `LeaseError`, `FillError` and `RelocateError`, and the payloads `Oversize`, `AllocFailed`, `NoSpace` and `Underflow`.
- The constants `MIN_POOLED_LEN` and `DEFAULT_MAX_HEAP_LEN`.
- `LocalSlabPool` and `SlabLease`, behind `alloc` or `std`: the slab pool, one page-aligned arena of fixed-size slots per size class, and its lease. The pool checks out by size or by class, falls back to the heap under its `HeapFallback`, and reports `ClassStats` per class. The lease has `HeapLease`'s window, and adds `slot`, `is_heap`, `as_ptr`, `as_mut_ptr`, `into_vec` for a heap-backed lease, and `to_vec`.
- The configuration: `PoolConfig`, `ClassSpec` and `HeapFallback`, and `ResolvedConfig`, which `PoolConfig::resolve` checks; `SizeClass` and `SlotId`.
- `BuildError`, and its payloads `TooManyClasses`, `BadAlign` and `ClassFault`; `CheckoutError::Exhausted` and `CheckoutError::NoSuchClass`.
- With `std` on Linux, `LocalSlabPool` maps its arenas itself, each as private anonymous memory with a page without access behind it. Every other build takes them from the global allocator.
- `PoolConfig::with_prefault`, which touches every page of the arenas while the pool is built, and `PoolConfig::with_lock`, which locks mapped arenas into memory. `BuildError::Lock`, with its payload `LockRefused`, says how much memory the lock needed and how much the process may lock; `BuildError::LockUnsupported` is the refusal of a pool whose arenas are not mapped.
- `ResolvedConfig::footprint`: every byte that a pool will take, before it is built.
- `LocalSlabPool::checkout_slot`: a slot or nothing, never a heap lease. `LocalSlabPool::zeroize_on_return`: whether the pool's leases wipe what they committed.
- `LocalSlabPool::trim`, and its report `Trimmed`: the memory of free slots goes back to the system, in the whole pages that no other slot touches.
- `SlabLease::into_shared` and `SharedLease`: the data of a slab lease for several readers, such as one message that goes to many connections. A clone copies no byte and allocates nothing, and the slot goes back with the last of them.
- The constants `DEFAULT_SLOT_ALIGN`, `MAX_CLASSES` and `MAX_SLOTS`.
- The `std` tier depends on rustix 1.1.6, with `param` and `use-libc-auxv`, on Unix other than ESP-IDF, for the page size, and on Linux with `mm` and `process` too, for the mapped arenas.
- `ScratchSlab`, `ScratchGuard`, `ScratchScope` and `ScratchBusy`, behind `alloc` or `std`: a safe, reusable per-worker scratch buffer, zeroed once at construction, with bump scopes, dynamic shared borrows and an optional wipe, under which every access opens on zeros.
- `LocalVecCache`, `VecCacheConfig`, `Recycled`, `VecCacheStats` and `VecCacheError`, behind `alloc` or `std`: a safe, thread-local fixed-budget LIFO cache of pre-reserved `Vec<u8>` buffers with optional wipe-on-return and refusal counters.
