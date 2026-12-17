# Changelog

## [0.0.0] - unreleased

### Added

- `HeapBufPool` and `HeapLease`, behind `alloc` or `std`: a pool that makes one heap allocation per checkout, and its lease, a byte window over that buffer. The lease reads and writes through `data`, `data_mut`, `spare_mut`, `commit`, `fill_with` and `extend_from_slice`; moves its window with `consume`, `compact` and `clear`; grows through `relocate`; and hands its data over with `into_vec`. A pool can wipe what its leases committed when they are returned.
- The sealed traits `BufPool` and `BufLease`, which every pool and lease of the crate implements.
- The errors `CheckoutError`, `LeaseError`, `FillError` and `RelocateError`, and the payloads `Oversize`, `AllocFailed`, `NoSpace` and `Underflow`.
- The constants `MIN_POOLED_LEN` and `DEFAULT_MAX_HEAP_LEN`.
