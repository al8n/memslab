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
- The constants `DEFAULT_SLOT_ALIGN`, `MAX_CLASSES` and `MAX_SLOTS`.
- The `std` tier depends on rustix 1.1.6, with `param` and `use-libc-auxv`, on Unix other than ESP-IDF, for the page size.
- `ScratchSlab`, `ScratchGuard`, `ScratchScope` and `ScratchBusy`, behind `alloc` or `std`: a safe, reusable per-worker scratch buffer, zeroed once at construction, with bump scopes, dynamic shared borrows and an optional wipe, under which every access opens on zeros.
- `LocalVecCache`, `VecCacheConfig`, `Recycled`, `VecCacheStats`, `VecCacheError` and `InFlightVec`, behind `alloc` or `std`: a safe, thread-local fixed-budget LIFO cache of pre-reserved `Vec<u8>` buffers with optional wipe-on-return, refusal counters and a leak-on-drop in-flight holder.
