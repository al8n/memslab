# Changelog

## [0.0.0] - unreleased

- `Sealable`, a global allocator that hands everything on to another one, and knows which threads are sealed.
- `seal`, with `OnAllocation`: from then on an allocation on this thread ends the process, or is counted. It fails if `Sealable` is not the program's allocator.
- `exempt`: a call that may allocate all the same.
