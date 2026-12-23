//! The link-time half of memslab's panic-freedom contract, for the heap and
//! slab capsules.
//!
//! Adapted from al8n/memspan, `no-panic-shims/src/main.rs` at `e793502`
//! (main; identical at `7485974`). The `shim!` macro and the `lie` shim are
//! memspan's; the shims, the checks in `main` and this text are memslab's.
//!
//! Each `HeapBufPool`, `HeapLease`, `LocalSlabPool` and `SlabLease` operation
//! a caller reaches is wrapped below in a `#[no_panic]` shim: once as the
//! inherent method, and once more through the `BufPool` or `BufLease` method
//! that forwards to it, where there is one. `PoolConfig::resolve` has one too,
//! since it reaches the host's page-size query. A shim whose body still holds a panic edge after optimization
//! refers to a symbol nothing defines, so the release build of this binary
//! fails to link, and the error names the shim. Every shim takes its arguments
//! through `black_box`, so the optimizer knows none of them, and every refusal
//! path stays in the shim.
//!
//! A link proves something only about the shims the linker was handed, so:
//!
//! - every shim is called, by `call_every_shim`: one that is not is dead code,
//!   which `-Dwarnings` refuses;
//! - every shim is `#[inline(never)]` and returns its answer through
//!   `black_box`, so it stays a function of its own that the optimizer cannot
//!   delete, and `ci/no_panic_shims.py` finds each one by name in the symbol
//!   table;
//! - the `lie` feature adds `shim_lie`, which does panic, and CI requires that
//!   build to fail to link naming it.
//!
//! One edge is not shimmed: the `Rc::new` that `LocalSlabPool::new` and
//! `from_resolved` end in, whose allocation failure aborts (design §2.3).
//! `shim_slab_build` covers everything before it: the arenas, their free
//! stacks, their lock and their prefault, and their drop. On Linux that is
//! every system call that maps an arena or gives it back.
//!
//! In a debug build the attribute is off, because unoptimized code keeps panic
//! edges the optimizer removes, and the binary only runs the shims. Run as CI
//! does, once per LTO shape:
//!
//! ```text
//! python3 ci/no_panic_shims.py
//! CARGO_PROFILE_RELEASE_LTO=fat python3 ci/no_panic_shims.py
//! ```

use std::{hint::black_box, mem::MaybeUninit, process::ExitCode};

use memslab::{
  BufLease, BufPool, ClassSpec, DEFAULT_MAX_HEAP_LEN, HeapBufPool, HeapFallback, HeapLease,
  InFlightVec, LocalSlabPool, LocalVecCache, PoolConfig, Recycled, ResolvedConfig, ScratchGuard,
  ScratchSlab, SizeClass, SlabLease, SlotId, VecCacheConfig,
};

/// One shim: `#[no_panic]` in a release build, never inlined, and its answer
/// through `black_box`, so the call to it cannot be deleted.
macro_rules! shim {
  ($(#[$meta:meta])* fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $ret:ty $body:block) => {
    $(#[$meta])*
    #[cfg_attr(not(debug_assertions), no_panic::no_panic)]
    #[inline(never)]
    fn $name($($arg: $ty),*) -> $ret {
      // The shim's own name, through `black_box`: no two shims compile to the
      // same code, so LLVM merges none of them away and each keeps its symbol.
      ::std::hint::black_box(::core::stringify!($name));
      ::std::hint::black_box($body)
    }
  };
}

/// Declares the shims, and `SHIMS`, their names: a shim cannot be declared
/// and left out of the list the symbol check reads.
macro_rules! shims {
  ($($(#[$meta:meta])* fn $name:ident($($arg:ident: $ty:ty),* $(,)?) -> $ret:ty $body:block)*) => {
    $(
      shim! {
        $(#[$meta])*
        fn $name($($arg: $ty),*) -> $ret $body
      }
    )*

    /// Every shim's name, in declaration order.
    const SHIMS: &[&str] = &[$(::core::stringify!($name)),*];
  };
}

/// The bytes a shim copies into a lease: more than any one write it makes.
static FILL: [u8; 4096] = [0xA5; 4096];

/// Copies `min(n, spare.len(), FILL.len())` bytes of `FILL` into the front of
/// `spare`, and returns them, initialized.
#[inline]
fn fill_prefix(spare: &mut [MaybeUninit<u8>], n: usize) -> &mut [u8] {
  let k = n.min(spare.len()).min(FILL.len());
  match (spare.get_mut(..k), FILL.get(..k)) {
    (Some(prefix), Some(src)) => prefix.write_copy_of_slice(src),
    _ => &mut [],
  }
}

shims! {
  /// A checkout, whose lease drops at once: its capacity, or 0 when the
  /// checkout is refused.
  fn shim_heap_checkout(pool: &HeapBufPool, min_len: usize) -> usize {
    match pool.checkout(min_len) {
      Ok(lease) => lease.capacity(),
      Err(_) => 0,
    }
  }

  /// A lease's return: its drop, which wipes when its pool asks for that.
  fn shim_heap_return(lease: HeapLease) -> usize {
    let len = lease.len();
    drop(lease);
    len
  }

  /// `min(n, spare_len)` bytes written into the spare, then `commit`:
  /// whether the commit succeeded.
  fn shim_heap_commit(lease: &mut HeapLease, n: usize) -> bool {
    let written = fill_prefix(lease.spare_mut(), n).len();
    // SAFETY: `fill_prefix` initialized the first `written` bytes of the
    // spare.
    unsafe { lease.commit(written) }.is_ok()
  }

  /// `fill_with`, whose closure copies `min(n, spare_len)` bytes into the
  /// spare and returns them: the count appended, or 0 on a refusal.
  fn shim_heap_fill_with(lease: &mut HeapLease, n: usize) -> usize {
    lease
      .fill_with(|spare| Ok::<_, ()>(fill_prefix(spare, n)))
      .unwrap_or(0)
  }

  /// `extend_from_slice`: whether `src` fit.
  fn shim_heap_extend(lease: &mut HeapLease, src: &[u8]) -> bool {
    lease.extend_from_slice(src).is_ok()
  }

  /// `consume`: whether `n` was within the data.
  fn shim_heap_consume(lease: &mut HeapLease, n: usize) -> bool {
    lease.consume(n).is_ok()
  }

  /// `compact`: the spare it leaves.
  fn shim_heap_compact(lease: &mut HeapLease) -> usize {
    lease.compact();
    lease.spare_len()
  }

  /// `relocate`, whose resulting lease drops at once: the capacity of the
  /// lease it returned, or of the one its refusal handed back.
  fn shim_heap_relocate(lease: HeapLease, min_len: usize) -> usize {
    match lease.relocate(min_len) {
      Ok(moved) => moved.capacity(),
      Err(refused) => refused.into_lease().capacity(),
    }
  }

  /// `into_vec`, whose `Vec` drops at once: its length.
  fn shim_heap_into_vec(lease: HeapLease) -> usize {
    lease.into_vec().len()
  }

  /// `data`: its length.
  fn shim_heap_data(lease: &HeapLease) -> usize {
    lease.data().len()
  }

  /// `data_mut`, which writes its first byte: its length.
  fn shim_heap_data_mut(lease: &mut HeapLease) -> usize {
    let data = lease.data_mut();
    if let Some(first) = data.first_mut() {
      *first = 0x77;
    }
    data.len()
  }

  /// `clear`: the spare it leaves.
  fn shim_heap_clear(lease: &mut HeapLease) -> usize {
    lease.clear();
    lease.spare_len()
  }

  /// `is_empty`.
  fn shim_heap_is_empty(lease: &HeapLease) -> bool {
    lease.is_empty()
  }

  /// `capacity`.
  fn shim_heap_capacity(lease: &HeapLease) -> usize {
    lease.capacity()
  }

  /// `len`.
  fn shim_heap_len(lease: &HeapLease) -> usize {
    lease.len()
  }

  /// `spare_len`.
  fn shim_heap_spare_len(lease: &HeapLease) -> usize {
    lease.spare_len()
  }

  /// `spare_mut`: its length.
  fn shim_heap_spare_mut(lease: &mut HeapLease) -> usize {
    lease.spare_mut().len()
  }

  /// `BufPool::checkout`, whose lease drops at once: its capacity, or 0 when
  /// the checkout is refused.
  fn shim_trait_checkout(pool: &HeapBufPool, min_len: usize) -> usize {
    match BufPool::checkout(pool, min_len) {
      Ok(lease) => BufLease::capacity(&lease),
      Err(_) => 0,
    }
  }

  /// `BufLease::capacity`.
  fn shim_trait_capacity(lease: &HeapLease) -> usize {
    BufLease::capacity(lease)
  }

  /// `BufLease::len`.
  fn shim_trait_len(lease: &HeapLease) -> usize {
    BufLease::len(lease)
  }

  /// `BufLease::is_empty`.
  fn shim_trait_is_empty(lease: &HeapLease) -> bool {
    BufLease::is_empty(lease)
  }

  /// `BufLease::spare_len`.
  fn shim_trait_spare_len(lease: &HeapLease) -> usize {
    BufLease::spare_len(lease)
  }

  /// `BufLease::data`: its length.
  fn shim_trait_data(lease: &HeapLease) -> usize {
    BufLease::data(lease).len()
  }

  /// `BufLease::data_mut`, which writes its first byte: its length.
  fn shim_trait_data_mut(lease: &mut HeapLease) -> usize {
    let data = BufLease::data_mut(lease);
    if let Some(first) = data.first_mut() {
      *first = 0x77;
    }
    data.len()
  }

  /// `BufLease::spare_mut`: its length.
  fn shim_trait_spare_mut(lease: &mut HeapLease) -> usize {
    BufLease::spare_mut(lease).len()
  }

  /// `min(n, spare_len)` bytes written through `BufLease::spare_mut`, then
  /// `BufLease::commit`: whether the commit succeeded.
  fn shim_trait_commit(lease: &mut HeapLease, n: usize) -> bool {
    let written = fill_prefix(BufLease::spare_mut(lease), n).len();
    // SAFETY: `fill_prefix` initialized the first `written` bytes of the
    // spare.
    unsafe { BufLease::commit(lease, written) }.is_ok()
  }

  /// `BufLease::fill_with` over `fill_prefix`: the count appended, or 0 on a
  /// refusal.
  fn shim_trait_fill_with(lease: &mut HeapLease, n: usize) -> usize {
    BufLease::fill_with(lease, |spare| Ok::<_, ()>(fill_prefix(spare, n))).unwrap_or(0)
  }

  /// `BufLease::extend_from_slice`: whether `src` fit.
  fn shim_trait_extend(lease: &mut HeapLease, src: &[u8]) -> bool {
    BufLease::extend_from_slice(lease, src).is_ok()
  }

  /// `BufLease::consume`: whether `n` was within the data.
  fn shim_trait_consume(lease: &mut HeapLease, n: usize) -> bool {
    BufLease::consume(lease, n).is_ok()
  }

  /// `BufLease::compact`: the spare it leaves.
  fn shim_trait_compact(lease: &mut HeapLease) -> usize {
    BufLease::compact(lease);
    BufLease::spare_len(lease)
  }

  /// `BufLease::clear`: the spare it leaves.
  fn shim_trait_clear(lease: &mut HeapLease) -> usize {
    BufLease::clear(lease);
    BufLease::spare_len(lease)
  }

  /// `BufLease::relocate`, whose resulting lease drops at once: the capacity
  /// of the lease it returned, or of the one its refusal handed back.
  fn shim_trait_relocate(lease: HeapLease, min_len: usize) -> usize {
    match BufLease::relocate(lease, min_len) {
      Ok(moved) => BufLease::capacity(&moved),
      Err(refused) => BufLease::capacity(&refused.into_lease()),
    }
  }

  /// `PoolConfig::resolve`: the resolved class count, or 0 on a refusal. It
  /// reaches the page-size query, which rustix's default Linux backend would
  /// reach through an `unwrap`, so it proves the `use-libc-auxv` route cannot
  /// panic.
  fn shim_slab_resolve(config: &PoolConfig) -> usize {
    match config.resolve() {
      Ok(resolved) => resolved.classes().len(),
      Err(_) => 0,
    }
  }

  /// A slab checkout, whose lease drops at once: its capacity, or 0 when the
  /// checkout is refused.
  fn shim_slab_checkout(pool: &LocalSlabPool, min_len: usize) -> usize {
    match pool.checkout(min_len) {
      Ok(lease) => lease.capacity(),
      Err(_) => 0,
    }
  }

  /// `checkout_class`, whose lease drops at once: its capacity, or 0 when the
  /// checkout is refused.
  fn shim_slab_checkout_class(pool: &LocalSlabPool, class: SizeClass) -> usize {
    match pool.checkout_class(class) {
      Ok(lease) => lease.capacity(),
      Err(_) => 0,
    }
  }

  /// `checkout_slot`, whose lease drops at once: its capacity, or 0 when the
  /// class has no slot to give.
  fn shim_slab_checkout_slot(pool: &LocalSlabPool, class: SizeClass) -> usize {
    match pool.checkout_slot(class) {
      Some(lease) => lease.capacity(),
      None => 0,
    }
  }

  /// `trim`: the slots and the bytes that went back.
  fn shim_slab_trim(pool: &LocalSlabPool, keep: u16) -> (u32, usize) {
    let trimmed = pool.trim(keep);
    (trimmed.slots(), trimmed.bytes())
  }

  /// `footprint`.
  fn shim_slab_footprint(config: &ResolvedConfig) -> usize {
    config.footprint()
  }

  /// A checkout above every class, which takes the oversize handler: the heap
  /// lease's capacity, or 0 when the checkout is refused. `main` feeds it only
  /// sizes above every class.
  fn shim_slab_checkout_oversize(pool: &LocalSlabPool, min_len: usize) -> usize {
    match pool.checkout(min_len) {
      Ok(lease) => lease.capacity(),
      Err(_) => 0,
    }
  }

  /// `class_for`: the class's index, or `usize::MAX` when no class holds
  /// `min_len`.
  fn shim_slab_class_for(pool: &LocalSlabPool, min_len: usize) -> usize {
    pool.class_for(min_len).map_or(usize::MAX, SizeClass::index)
  }

  /// `stats`: the slot count, the free slots and the fallbacks, or zeroes for
  /// a class the pool lacks.
  fn shim_slab_stats(pool: &LocalSlabPool, class: SizeClass) -> (u16, u16, u32) {
    pool.stats(class).map_or((0, 0, 0), |stats| {
      (stats.slots(), stats.free(), stats.fallbacks())
    })
  }

  /// `classes`: the sum of the slot sizes.
  fn shim_slab_classes(pool: &LocalSlabPool) -> u32 {
    pool
      .classes()
      .fold(0_u32, |sum, (_, spec)| sum.wrapping_add(spec.slot_size()))
  }

  /// `oversize_fallbacks`.
  fn shim_slab_oversize_fallbacks(pool: &LocalSlabPool) -> u32 {
    pool.oversize_fallbacks()
  }

  /// `zeroize_on_return`.
  fn shim_slab_zeroize_on_return(pool: &LocalSlabPool) -> bool {
    pool.zeroize_on_return()
  }

  /// `slot_align`.
  fn shim_slab_slot_align(pool: &LocalSlabPool) -> usize {
    pool.slot_align()
  }

  /// `arena_align`.
  fn shim_slab_arena_align(pool: &LocalSlabPool) -> usize {
    pool.arena_align()
  }

  /// A slab lease's return: its drop, which wipes when its pool asks for
  /// that, then pushes its slot or frees its heap buffer, and, when it holds
  /// the pool's last `Rc`, frees the arenas.
  fn shim_slab_return(lease: SlabLease) -> usize {
    let len = lease.len();
    drop(lease);
    len
  }

  /// `min(n, spare_len)` bytes written into the spare, then `commit`:
  /// whether the commit succeeded.
  fn shim_slab_commit(lease: &mut SlabLease, n: usize) -> bool {
    let written = fill_prefix(lease.spare_mut(), n).len();
    // SAFETY: `fill_prefix` initialized the first `written` bytes of the
    // spare.
    unsafe { lease.commit(written) }.is_ok()
  }

  /// `fill_with`, whose closure copies `min(n, spare_len)` bytes into the
  /// spare and returns them: the count appended, or 0 on a refusal.
  fn shim_slab_fill_with(lease: &mut SlabLease, n: usize) -> usize {
    lease
      .fill_with(|spare| Ok::<_, ()>(fill_prefix(spare, n)))
      .unwrap_or(0)
  }

  /// `extend_from_slice`: whether `src` fit.
  fn shim_slab_extend(lease: &mut SlabLease, src: &[u8]) -> bool {
    lease.extend_from_slice(src).is_ok()
  }

  /// `consume`: whether `n` was within the data.
  fn shim_slab_consume(lease: &mut SlabLease, n: usize) -> bool {
    lease.consume(n).is_ok()
  }

  /// `compact`: the spare it leaves.
  fn shim_slab_compact(lease: &mut SlabLease) -> usize {
    lease.compact();
    lease.spare_len()
  }

  /// `clear`: the spare it leaves.
  fn shim_slab_clear(lease: &mut SlabLease) -> usize {
    lease.clear();
    lease.spare_len()
  }

  /// `relocate`, whose resulting lease drops at once: the capacity of the
  /// lease it returned, or of the one its refusal handed back.
  fn shim_slab_relocate(lease: SlabLease, min_len: usize) -> usize {
    match lease.relocate(min_len) {
      Ok(moved) => moved.capacity(),
      Err(refused) => refused.into_lease().capacity(),
    }
  }

  /// `into_vec`, whose `Vec`, or the lease it handed back, drops at once:
  /// whether it handed over a `Vec`, and the data's length.
  fn shim_slab_into_vec(lease: SlabLease) -> (bool, usize) {
    match lease.into_vec() {
      Ok(vec) => (true, vec.len()),
      Err(lease) => (false, lease.len()),
    }
  }

  /// `data`: its length.
  fn shim_slab_data(lease: &SlabLease) -> usize {
    lease.data().len()
  }

  /// `data_mut`, which writes its first byte: its length.
  fn shim_slab_data_mut(lease: &mut SlabLease) -> usize {
    let data = lease.data_mut();
    if let Some(first) = data.first_mut() {
      *first = 0x77;
    }
    data.len()
  }

  /// `spare_mut`: its length.
  fn shim_slab_spare_mut(lease: &mut SlabLease) -> usize {
    lease.spare_mut().len()
  }

  /// `capacity`.
  fn shim_slab_capacity(lease: &SlabLease) -> usize {
    lease.capacity()
  }

  /// `len`.
  fn shim_slab_len(lease: &SlabLease) -> usize {
    lease.len()
  }

  /// `spare_len`.
  fn shim_slab_spare_len(lease: &SlabLease) -> usize {
    lease.spare_len()
  }

  /// `is_empty`.
  fn shim_slab_is_empty(lease: &SlabLease) -> bool {
    lease.is_empty()
  }

  /// `to_vec`, whose copy drops at once: its length, or `usize::MAX` when
  /// the copy is refused.
  fn shim_slab_to_vec(lease: &SlabLease) -> usize {
    lease.to_vec().map_or(usize::MAX, |copy| copy.len())
  }

  /// A pool's arenas built and dropped, without the `Rc` a pool holds them
  /// in: the class count, or 0 on a refusal.
  fn shim_slab_build(config: &ResolvedConfig) -> usize {
    memslab::__build_arenas_and_drop(config).unwrap_or(0)
  }

  /// `slot`.
  fn shim_slab_slot(lease: &SlabLease) -> Option<(SizeClass, SlotId)> {
    lease.slot()
  }

  /// `is_heap`.
  fn shim_slab_is_heap(lease: &SlabLease) -> bool {
    lease.is_heap()
  }

  /// `as_ptr`: its address.
  fn shim_slab_as_ptr(lease: &SlabLease) -> usize {
    lease.as_ptr().addr()
  }

  /// `as_mut_ptr`: its address.
  fn shim_slab_as_mut_ptr(lease: &mut SlabLease) -> usize {
    lease.as_mut_ptr().addr()
  }

  /// `BufPool::checkout` on the slab pool, whose lease drops at once: its
  /// capacity, or 0 when the checkout is refused.
  fn shim_slab_trait_checkout(pool: &LocalSlabPool, min_len: usize) -> usize {
    match BufPool::checkout(pool, min_len) {
      Ok(lease) => BufLease::capacity(&lease),
      Err(_) => 0,
    }
  }

  /// `BufLease::capacity` on a slab lease.
  fn shim_slab_trait_capacity(lease: &SlabLease) -> usize {
    BufLease::capacity(lease)
  }

  /// `BufLease::len` on a slab lease.
  fn shim_slab_trait_len(lease: &SlabLease) -> usize {
    BufLease::len(lease)
  }

  /// `BufLease::is_empty` on a slab lease.
  fn shim_slab_trait_is_empty(lease: &SlabLease) -> bool {
    BufLease::is_empty(lease)
  }

  /// `BufLease::spare_len` on a slab lease.
  fn shim_slab_trait_spare_len(lease: &SlabLease) -> usize {
    BufLease::spare_len(lease)
  }

  /// `BufLease::data` on a slab lease: its length.
  fn shim_slab_trait_data(lease: &SlabLease) -> usize {
    BufLease::data(lease).len()
  }

  /// `BufLease::data_mut` on a slab lease, which writes its first byte: its
  /// length.
  fn shim_slab_trait_data_mut(lease: &mut SlabLease) -> usize {
    let data = BufLease::data_mut(lease);
    if let Some(first) = data.first_mut() {
      *first = 0x77;
    }
    data.len()
  }

  /// `BufLease::spare_mut` on a slab lease: its length.
  fn shim_slab_trait_spare_mut(lease: &mut SlabLease) -> usize {
    BufLease::spare_mut(lease).len()
  }

  /// `min(n, spare_len)` bytes written through `BufLease::spare_mut`, then
  /// `BufLease::commit`, on a slab lease: whether the commit succeeded.
  fn shim_slab_trait_commit(lease: &mut SlabLease, n: usize) -> bool {
    let written = fill_prefix(BufLease::spare_mut(lease), n).len();
    // SAFETY: `fill_prefix` initialized the first `written` bytes of the
    // spare.
    unsafe { BufLease::commit(lease, written) }.is_ok()
  }

  /// `BufLease::fill_with` over `fill_prefix`, on a slab lease: the count
  /// appended, or 0 on a refusal.
  fn shim_slab_trait_fill_with(lease: &mut SlabLease, n: usize) -> usize {
    BufLease::fill_with(lease, |spare| Ok::<_, ()>(fill_prefix(spare, n))).unwrap_or(0)
  }

  /// `BufLease::extend_from_slice` on a slab lease: whether `src` fit.
  fn shim_slab_trait_extend(lease: &mut SlabLease, src: &[u8]) -> bool {
    BufLease::extend_from_slice(lease, src).is_ok()
  }

  /// `BufLease::consume` on a slab lease: whether `n` was within the data.
  fn shim_slab_trait_consume(lease: &mut SlabLease, n: usize) -> bool {
    BufLease::consume(lease, n).is_ok()
  }

  /// `BufLease::compact` on a slab lease: the spare it leaves.
  fn shim_slab_trait_compact(lease: &mut SlabLease) -> usize {
    BufLease::compact(lease);
    BufLease::spare_len(lease)
  }

  /// `BufLease::clear` on a slab lease: the spare it leaves.
  fn shim_slab_trait_clear(lease: &mut SlabLease) -> usize {
    BufLease::clear(lease);
    BufLease::spare_len(lease)
  }

  /// `BufLease::relocate` on a slab lease, whose resulting lease drops at
  /// once: the capacity of the lease it returned, or of the one its refusal
  /// handed back.
  fn shim_slab_trait_relocate(lease: SlabLease, min_len: usize) -> usize {
    match BufLease::relocate(lease, min_len) {
      Ok(moved) => BufLease::capacity(&moved),
      Err(refused) => BufLease::capacity(&refused.into_lease()),
    }
  }

  /// `ScratchSlab::new`: its length, or `usize::MAX` on allocation failure.
  fn shim_scratch_new(len: usize) -> usize {
    match ScratchSlab::new(len) {
      Ok(slab) => slab.len(),
      Err(_) => usize::MAX,
    }
  }

  /// `ScratchSlab::len`.
  fn shim_scratch_len(slab: &ScratchSlab) -> usize {
    slab.len()
  }

  /// `ScratchSlab::is_empty`.
  fn shim_scratch_is_empty(slab: &ScratchSlab) -> bool {
    slab.is_empty()
  }

  /// `ScratchSlab::get_mut`: writes `byte` into the first byte if non-empty,
  /// returning the buffer's length.
  fn shim_scratch_get_mut(slab: &mut ScratchSlab, byte: u8) -> usize {
    let buf = slab.get_mut();
    if let Some(first) = buf.first_mut() {
      *first = byte;
    }
    buf.len()
  }

  /// `ScratchSlab::scope` with two `take`s: total bytes taken.
  fn shim_scratch_take(slab: &mut ScratchSlab, a: usize, b: usize) -> usize {
    let mut scope = slab.scope();
    let taken_a = scope.take(a).map_or(0, |slice| {
      if let Some(first) = slice.first_mut() {
        *first = 0x5A;
      }
      slice.len()
    });
    let taken_b = scope.take(b).map_or(0, |slice| {
      if let Some(first) = slice.first_mut() {
        *first = 0xA5;
      }
      slice.len()
    });
    taken_a.saturating_add(taken_b)
  }

  /// `ScratchScope::remaining` after attempting `take(n)`.
  fn shim_scratch_remaining(slab: &mut ScratchSlab, n: usize) -> usize {
    let mut scope = slab.scope();
    let _ = scope.take(n);
    scope.remaining()
  }

  /// `ScratchSlab::try_borrow`: the guard's length, or `usize::MAX` if busy.
  fn shim_scratch_try_borrow(slab: &ScratchSlab) -> usize {
    match slab.try_borrow() {
      Ok(guard) => guard.len(),
      Err(_) => usize::MAX,
    }
  }

  /// `ScratchSlab::try_borrow` while another guard is alive: whether it
  /// returned `ScratchBusy`.
  fn shim_scratch_busy(slab: &ScratchSlab) -> bool {
    let Ok(_held) = slab.try_borrow() else {
      return false;
    };
    slab.try_borrow().is_err()
  }

  /// `ScratchGuard::deref`: its length and first byte (or 0).
  fn shim_scratch_guard_deref(guard: &ScratchGuard<'_>) -> (usize, u8) {
    (guard.len(), guard.first().copied().unwrap_or(0))
  }

  /// `ScratchGuard::deref_mut`: writes `byte` to the first byte if non-empty,
  /// returning the length.
  fn shim_scratch_guard_deref_mut(guard: &mut ScratchGuard<'_>, byte: u8) -> usize {
    if let Some(first) = guard.first_mut() {
      *first = byte;
    }
    guard.len()
  }

  /// `ScratchGuard::scope` and `take(n)`: remaining bytes.
  fn shim_scratch_guard_scope(guard: &mut ScratchGuard<'_>, n: usize) -> usize {
    let mut scope = guard.scope();
    if let Some(slice) = scope.take(n)
      && let Some(first) = slice.first_mut()
    {
      *first = 0x3C;
    }
    scope.remaining()
  }

  /// `ScratchSlab::with_wipe` and `ScratchSlab::drop`: its length.
  fn shim_scratch_drop(slab: ScratchSlab, wipe: bool) -> usize {
    let slab = slab.with_wipe(wipe);
    let len = slab.len();
    drop(slab);
    len
  }

  /// `LocalVecCache::new`: cached count, or `usize::MAX` on error.
  fn shim_vec_cache_new(config: VecCacheConfig) -> usize {
    match LocalVecCache::new(config) {
      Ok(cache) => cache.stats().cached(),
      Err(_) => usize::MAX,
    }
  }

  /// `LocalVecCache::take`: the popped `Vec`'s capacity, or `usize::MAX` when
  /// empty.
  fn shim_vec_cache_take(cache: &LocalVecCache) -> usize {
    cache.take().map_or(usize::MAX, |vec| vec.capacity())
  }

  /// `LocalVecCache::recycle`: numeric outcome tag (`0` Cached, `1` Full, `2`
  /// Undersized, `3` Oversized).
  fn shim_vec_cache_recycle(cache: &LocalVecCache, vec: Vec<u8>) -> u8 {
    match cache.recycle(vec) {
      Recycled::Cached => 0,
      Recycled::Full => 1,
      Recycled::Undersized => 2,
      Recycled::Oversized => 3,
      _ => 255,
    }
  }

  /// `LocalVecCache::config`: `(count, capacity, max_capacity, zeroize)`.
  fn shim_vec_cache_config(cache: &LocalVecCache) -> (usize, usize, usize, bool) {
    let cfg = cache.config();
    (
      cfg.count(),
      cfg.capacity(),
      cfg.max_capacity(),
      cfg.zeroize_on_return(),
    )
  }

  /// `LocalVecCache::accept_max`.
  fn shim_vec_cache_accept_max(cache: &LocalVecCache) -> usize {
    cache.accept_max()
  }

  /// `LocalVecCache::stats`: `(cached, misses, full, undersized, oversized)`.
  fn shim_vec_cache_stats(cache: &LocalVecCache) -> (usize, u64, u64, u64, u64) {
    let s = cache.stats();
    (s.cached(), s.misses(), s.full(), s.undersized(), s.oversized())
  }

  /// `LocalVecCache` drop: the cached count before dropping.
  fn shim_vec_cache_drop(cache: LocalVecCache) -> usize {
    let cached = cache.stats().cached();
    drop(cache);
    cached
  }

  /// `InFlightVec::new`.
  fn shim_in_flight_new(vec: Vec<u8>) -> InFlightVec {
    InFlightVec::new(vec)
  }

  /// `InFlightVec::as_ptr`: its address.
  fn shim_in_flight_as_ptr(held: &InFlightVec) -> usize {
    held.as_ptr().addr()
  }

  /// `InFlightVec::len`.
  fn shim_in_flight_len(held: &InFlightVec) -> usize {
    held.len()
  }

  /// `InFlightVec::is_empty`.
  fn shim_in_flight_is_empty(held: &InFlightVec) -> bool {
    held.is_empty()
  }

  /// `InFlightVec::complete`.
  fn shim_in_flight_complete(held: InFlightVec) -> Vec<u8> {
    held.complete()
  }

  /// `InFlightVec` drop (called with an empty `Vec` so nothing leaks).
  fn shim_in_flight_drop(held: InFlightVec) -> usize {
    let len = held.len();
    drop(held);
    len
  }
}

#[cfg(feature = "lie")]
shim! {
  /// MUST NOT LINK in a release build: indexing a slice whose length the
  /// optimizer cannot see keeps the bounds check's panic edge. It is fed like
  /// every real shim, so a build that lets it link proves nothing about them.
  fn shim_lie(input: &[u8]) -> u8 {
    input[0]
  }
}

/// A lease from `pool` whose data is `len` bytes.
fn lease_of(pool: &HeapBufPool, len: usize) -> HeapLease {
  let mut lease = pool
    .checkout(len)
    .expect("the checkout is within the limit");
  lease
    .extend_from_slice(&vec![0x5A; len])
    .expect("the data fits the lease it was checked out for");
  lease
}

/// Calls every shim once, each argument through `black_box`, on a fresh lease
/// of `len` bytes of data from `pool` where the shim takes a lease, and with
/// `n` as its size. Each answer that is not the one its operation must give
/// goes into `wrong`. Returns the number of calls.
fn call_every_shim(
  pool: &HeapBufPool,
  limit: usize,
  len: usize,
  n: usize,
  wrong: &mut Vec<String>,
) -> usize {
  let mut calls = 0_usize;
  let mut expect = |shim: &str, holds: bool| {
    calls += 1;
    if !holds {
      wrong.push(format!("{shim}: len {len}, n {n}, limit {limit}"));
    }
  };
  // What each operation must answer, whether a shim reaches it directly or
  // through a trait.
  let checked_out = |capacity: usize| {
    if n <= limit {
      capacity >= n
    } else {
      capacity == 0
    }
  };
  // A refusal hands the lease back, and a relocation with the room keeps its
  // buffer: either way the capacity is unchanged.
  let relocated = |before: usize, after: usize| {
    let needed = n.max(len);
    if needed > limit || needed <= before {
      after == before
    } else {
      after >= needed
    }
  };
  let src = vec![0x33; n];

  let capacity = shim_heap_checkout(black_box(pool), black_box(n));
  expect("shim_heap_checkout", checked_out(capacity));
  let capacity = shim_trait_checkout(black_box(pool), black_box(n));
  expect("shim_trait_checkout", checked_out(capacity));

  let returned = shim_heap_return(black_box(lease_of(pool, len)));
  expect("shim_heap_return", returned == len);

  let lease = lease_of(pool, len);
  let (capacity, spare) = (lease.capacity(), lease.spare_len());
  expect("shim_heap_data", shim_heap_data(black_box(&lease)) == len);
  expect("shim_trait_data", shim_trait_data(black_box(&lease)) == len);
  expect(
    "shim_heap_is_empty",
    shim_heap_is_empty(black_box(&lease)) == (len == 0),
  );
  expect(
    "shim_trait_is_empty",
    shim_trait_is_empty(black_box(&lease)) == (len == 0),
  );
  expect(
    "shim_heap_capacity",
    shim_heap_capacity(black_box(&lease)) == capacity,
  );
  expect(
    "shim_trait_capacity",
    shim_trait_capacity(black_box(&lease)) == capacity,
  );
  expect("shim_heap_len", shim_heap_len(black_box(&lease)) == len);
  expect("shim_trait_len", shim_trait_len(black_box(&lease)) == len);
  expect(
    "shim_heap_spare_len",
    shim_heap_spare_len(black_box(&lease)) == spare,
  );
  expect(
    "shim_trait_spare_len",
    shim_trait_spare_len(black_box(&lease)) == spare,
  );

  let mut lease = lease_of(pool, len);
  expect(
    "shim_heap_spare_mut",
    shim_heap_spare_mut(black_box(&mut lease)) == spare,
  );
  expect(
    "shim_trait_spare_mut",
    shim_trait_spare_mut(black_box(&mut lease)) == spare,
  );

  for (shim, data_mut) in [
    (
      "shim_heap_data_mut",
      shim_heap_data_mut as fn(&mut HeapLease) -> usize,
    ),
    ("shim_trait_data_mut", shim_trait_data_mut),
  ] {
    let mut lease = lease_of(pool, len);
    let written = data_mut(black_box(&mut lease));
    expect(
      shim,
      written == len && lease.data().first().is_none_or(|&byte| byte == 0x77),
    );
  }

  for (shim, commit) in [
    (
      "shim_heap_commit",
      shim_heap_commit as fn(&mut HeapLease, usize) -> bool,
    ),
    ("shim_trait_commit", shim_trait_commit),
  ] {
    let mut lease = lease_of(pool, len);
    let written = n.min(spare).min(FILL.len());
    let committed = commit(black_box(&mut lease), black_box(n));
    expect(shim, committed && lease.len() == len + written);
  }

  for (shim, fill_with) in [
    (
      "shim_heap_fill_with",
      shim_heap_fill_with as fn(&mut HeapLease, usize) -> usize,
    ),
    ("shim_trait_fill_with", shim_trait_fill_with),
  ] {
    let mut lease = lease_of(pool, len);
    let wanted = n.min(spare).min(FILL.len());
    let filled = fill_with(black_box(&mut lease), black_box(n));
    expect(shim, filled == wanted && lease.len() == len + wanted);
  }

  for (shim, extend) in [
    (
      "shim_heap_extend",
      shim_heap_extend as fn(&mut HeapLease, &[u8]) -> bool,
    ),
    ("shim_trait_extend", shim_trait_extend),
  ] {
    let mut lease = lease_of(pool, len);
    let extended = extend(black_box(&mut lease), black_box(&src));
    expect(shim, extended == (n <= spare));
  }

  for (shim, consume) in [
    (
      "shim_heap_consume",
      shim_heap_consume as fn(&mut HeapLease, usize) -> bool,
    ),
    ("shim_trait_consume", shim_trait_consume),
  ] {
    let mut lease = lease_of(pool, len);
    let consumed = consume(black_box(&mut lease), black_box(n));
    expect(shim, consumed == (n <= len));
  }

  for (shim, compact) in [
    (
      "shim_heap_compact",
      shim_heap_compact as fn(&mut HeapLease) -> usize,
    ),
    ("shim_trait_compact", shim_trait_compact),
  ] {
    let mut lease = lease_of(pool, len);
    lease.consume(len / 2).expect("half the data is within it");
    let left = compact(black_box(&mut lease));
    expect(shim, left == capacity - (len - len / 2));
  }

  for (shim, clear) in [
    (
      "shim_heap_clear",
      shim_heap_clear as fn(&mut HeapLease) -> usize,
    ),
    ("shim_trait_clear", shim_trait_clear),
  ] {
    let mut lease = lease_of(pool, len);
    let left = clear(black_box(&mut lease));
    expect(shim, left == capacity && lease.is_empty());
  }

  for (shim, relocate) in [
    (
      "shim_heap_relocate",
      shim_heap_relocate as fn(HeapLease, usize) -> usize,
    ),
    ("shim_trait_relocate", shim_trait_relocate),
  ] {
    let lease = lease_of(pool, len);
    let after = relocate(black_box(lease), black_box(n));
    expect(shim, relocated(capacity, after));
  }

  let handed_over = shim_heap_into_vec(black_box(lease_of(pool, len)));
  expect("shim_heap_into_vec", handed_over == len);

  calls
}

/// The default classes' slot sizes and slot counts, smallest first.
const SLAB_SIZES: [usize; 4] = [4 << 10, 16 << 10, 64 << 10, 256 << 10];
const SLAB_SLOTS: [u16; 4] = [256, 256, 64, 16];

/// Eight classes of one slot each, whose `SizeClass`es name classes that a
/// pool of the default classes has, and classes it lacks.
const EIGHT_CLASSES: [ClassSpec; 8] = [
  ClassSpec::new(4 << 10, 1),
  ClassSpec::new(8 << 10, 1),
  ClassSpec::new(12 << 10, 1),
  ClassSpec::new(16 << 10, 1),
  ClassSpec::new(20 << 10, 1),
  ClassSpec::new(24 << 10, 1),
  ClassSpec::new(28 << 10, 1),
  ClassSpec::new(32 << 10, 1),
];

/// What a pool of the default classes was built with, for the answers its
/// shims must give.
struct Policy {
  /// The fallback is `Never`.
  never: bool,
  /// The limit on one heap allocation.
  max_heap_len: usize,
  /// Its leases wipe what they committed.
  zeroize: bool,
}

impl Policy {
  /// The capacity a checkout of `min_len` must give while every slot is
  /// free: the smallest class that holds it; above every class, a heap lease
  /// of exactly `min_len` where the fallback allows it; or 0 for a refusal.
  fn checkout(&self, min_len: usize) -> usize {
    match SLAB_SIZES.iter().find(|&&size| min_len <= size) {
      Some(&size) => size,
      None if self.never || min_len > self.max_heap_len => 0,
      None => min_len,
    }
  }
}

/// A lease of 4096 bytes from `pool` whose data is `len` bytes: a slot of
/// class 0, or, with `heap`, the heap lease the fallback gives an exhausted
/// class 0.
fn slab_lease_of(pool: &LocalSlabPool, len: usize, heap: bool) -> SlabLease {
  let class = pool.class_for(0).expect("the pool has a class 0");
  let mut lease = if heap {
    let slots = pool.stats(class).expect("class 0 has statistics").slots();
    let held: Vec<SlabLease> = (0..slots)
      .map(|_| pool.checkout_class(class).expect("class 0 has a free slot"))
      .collect();
    let lease = pool
      .checkout_class(class)
      .expect("the fallback serves an exhausted class 0");
    drop(held);
    lease
  } else {
    pool.checkout_class(class).expect("class 0 has a free slot")
  };
  assert_eq!(lease.is_heap(), heap, "the lease's backing");
  lease
    .extend_from_slice(&vec![0x5A; len])
    .expect("the data fits the lease");
  lease
}

/// Calls every slab shim but `shim_slab_resolve` once, each argument through
/// `black_box`, on a fresh lease of `len` bytes of data from `pool` (a heap
/// lease with `heap`) where the shim takes a lease, and with `n` as its size.
/// `other` holds eight `SizeClass`es, of which `pool` has the first four.
/// Each answer that is not the one its operation must give goes into `wrong`.
/// Returns the number of calls.
fn call_every_slab_shim(
  pool: &LocalSlabPool,
  policy: &Policy,
  other: &[SizeClass],
  len: usize,
  heap: bool,
  n: usize,
  wrong: &mut Vec<String>,
) -> usize {
  let mut calls = 0_usize;
  let mut expect = |shim: &str, holds: bool| {
    calls += 1;
    if !holds {
      wrong.push(format!(
        "{shim}: len {len}, heap {heap}, n {n}, never {}, max_heap_len {}",
        policy.never, policy.max_heap_len
      ));
    }
  };
  // A refusal hands the lease back, and a relocation with the room keeps its
  // buffer: either way the capacity is unchanged.
  let relocated = |before: usize, after: usize| {
    let needed = n.max(len);
    if needed <= before {
      return after == before;
    }
    match policy.checkout(needed) {
      0 => after == before,
      capacity => after == capacity,
    }
  };
  let capacity = 4096;
  let spare = capacity - len;
  // Long enough to overflow every lease the shims write to.
  let src = vec![0x33; n.min(2 * capacity)];

  let class = other[n % other.len()];
  let class_size = SLAB_SIZES.get(class.index()).copied().unwrap_or(0);
  let class_stats = SLAB_SLOTS
    .get(class.index())
    .map_or((0, 0), |&slots| (slots, slots));

  expect(
    "shim_slab_checkout",
    shim_slab_checkout(black_box(pool), black_box(n)) == policy.checkout(n),
  );
  expect(
    "shim_slab_trait_checkout",
    shim_slab_trait_checkout(black_box(pool), black_box(n)) == policy.checkout(n),
  );
  if n > SLAB_SIZES[3] {
    expect(
      "shim_slab_checkout_oversize",
      shim_slab_checkout_oversize(black_box(pool), black_box(n)) == policy.checkout(n),
    );
  }
  expect(
    "shim_slab_checkout_class",
    shim_slab_checkout_class(black_box(pool), black_box(class)) == class_size,
  );
  expect(
    "shim_slab_checkout_slot",
    shim_slab_checkout_slot(black_box(pool), black_box(class)) == class_size,
  );
  expect(
    "shim_slab_class_for",
    shim_slab_class_for(black_box(pool), black_box(n))
      == SLAB_SIZES
        .iter()
        .position(|&size| n <= size)
        .unwrap_or(usize::MAX),
  );
  let (slots, free, fallbacks) = shim_slab_stats(black_box(pool), black_box(class));
  expect(
    "shim_slab_stats",
    (slots, free) == class_stats
      && fallbacks == pool.stats(class).map_or(0, |stats| stats.fallbacks()),
  );
  expect(
    "shim_slab_classes",
    shim_slab_classes(black_box(pool)) == 348_160,
  );
  expect(
    "shim_slab_oversize_fallbacks",
    shim_slab_oversize_fallbacks(black_box(pool)) == pool.oversize_fallbacks(),
  );
  expect(
    "shim_slab_zeroize_on_return",
    shim_slab_zeroize_on_return(black_box(pool)) == policy.zeroize,
  );
  expect(
    "shim_slab_slot_align",
    shim_slab_slot_align(black_box(pool)) == 4096,
  );
  let arena_align = shim_slab_arena_align(black_box(pool));
  expect(
    "shim_slab_arena_align",
    arena_align.is_power_of_two() && arena_align >= 4096,
  );

  // No lease is out yet, so the trim goes through all but `keep` of each class.
  // On pages of 4 KiB each of those slots is whole pages.
  let keep = u16::try_from(n % 300).expect("300 fits a u16");
  let trimmed = shim_slab_trim(black_box(pool), black_box(keep));
  let cold = SLAB_SLOTS.map(|slots| slots.saturating_sub(keep));
  let slots: u32 = cold.iter().map(|&slots| u32::from(slots)).sum();
  let bytes: usize = cold
    .iter()
    .zip(SLAB_SIZES)
    .map(|(&slots, size)| usize::from(slots) * size)
    .sum();
  expect(
    "shim_slab_trim",
    if !cfg!(target_os = "linux") {
      trimmed == (0, 0)
    } else if arena_align == 4096 {
      trimmed == (slots, bytes)
    } else {
      trimmed.0 <= slots && trimmed.1 <= bytes
    },
  );

  let returned = shim_slab_return(black_box(slab_lease_of(pool, len, heap)));
  expect("shim_slab_return", returned == len);

  let lease = slab_lease_of(pool, len, heap);
  let start = lease.data().as_ptr().addr();
  expect("shim_slab_data", shim_slab_data(black_box(&lease)) == len);
  expect(
    "shim_slab_trait_data",
    shim_slab_trait_data(black_box(&lease)) == len,
  );
  expect(
    "shim_slab_is_empty",
    shim_slab_is_empty(black_box(&lease)) == (len == 0),
  );
  expect(
    "shim_slab_trait_is_empty",
    shim_slab_trait_is_empty(black_box(&lease)) == (len == 0),
  );
  expect(
    "shim_slab_capacity",
    shim_slab_capacity(black_box(&lease)) == capacity,
  );
  expect(
    "shim_slab_trait_capacity",
    shim_slab_trait_capacity(black_box(&lease)) == capacity,
  );
  expect("shim_slab_len", shim_slab_len(black_box(&lease)) == len);
  expect(
    "shim_slab_trait_len",
    shim_slab_trait_len(black_box(&lease)) == len,
  );
  expect(
    "shim_slab_spare_len",
    shim_slab_spare_len(black_box(&lease)) == spare,
  );
  expect(
    "shim_slab_trait_spare_len",
    shim_slab_trait_spare_len(black_box(&lease)) == spare,
  );
  expect(
    "shim_slab_slot",
    shim_slab_slot(black_box(&lease)).is_some_and(|(class, _)| class.index() == 0) != heap,
  );
  expect(
    "shim_slab_is_heap",
    shim_slab_is_heap(black_box(&lease)) == heap,
  );
  expect(
    "shim_slab_to_vec",
    shim_slab_to_vec(black_box(&lease)) == len,
  );
  // A fresh lease's data starts at the buffer's start.
  expect(
    "shim_slab_as_ptr",
    shim_slab_as_ptr(black_box(&lease)) == start,
  );

  let mut lease = slab_lease_of(pool, len, heap);
  let start = lease.data().as_ptr().addr();
  expect(
    "shim_slab_as_mut_ptr",
    shim_slab_as_mut_ptr(black_box(&mut lease)) == start,
  );
  expect(
    "shim_slab_spare_mut",
    shim_slab_spare_mut(black_box(&mut lease)) == spare,
  );
  expect(
    "shim_slab_trait_spare_mut",
    shim_slab_trait_spare_mut(black_box(&mut lease)) == spare,
  );

  for (shim, data_mut) in [
    (
      "shim_slab_data_mut",
      shim_slab_data_mut as fn(&mut SlabLease) -> usize,
    ),
    ("shim_slab_trait_data_mut", shim_slab_trait_data_mut),
  ] {
    let mut lease = slab_lease_of(pool, len, heap);
    let written = data_mut(black_box(&mut lease));
    expect(
      shim,
      written == len && lease.data().first().is_none_or(|&byte| byte == 0x77),
    );
  }

  for (shim, commit) in [
    (
      "shim_slab_commit",
      shim_slab_commit as fn(&mut SlabLease, usize) -> bool,
    ),
    ("shim_slab_trait_commit", shim_slab_trait_commit),
  ] {
    let mut lease = slab_lease_of(pool, len, heap);
    let written = n.min(spare).min(FILL.len());
    let committed = commit(black_box(&mut lease), black_box(n));
    expect(shim, committed && lease.len() == len + written);
  }

  for (shim, fill_with) in [
    (
      "shim_slab_fill_with",
      shim_slab_fill_with as fn(&mut SlabLease, usize) -> usize,
    ),
    ("shim_slab_trait_fill_with", shim_slab_trait_fill_with),
  ] {
    let mut lease = slab_lease_of(pool, len, heap);
    let wanted = n.min(spare).min(FILL.len());
    let filled = fill_with(black_box(&mut lease), black_box(n));
    expect(shim, filled == wanted && lease.len() == len + wanted);
  }

  for (shim, extend) in [
    (
      "shim_slab_extend",
      shim_slab_extend as fn(&mut SlabLease, &[u8]) -> bool,
    ),
    ("shim_slab_trait_extend", shim_slab_trait_extend),
  ] {
    let mut lease = slab_lease_of(pool, len, heap);
    let extended = extend(black_box(&mut lease), black_box(&src));
    expect(shim, extended == (src.len() <= spare));
  }

  for (shim, consume) in [
    (
      "shim_slab_consume",
      shim_slab_consume as fn(&mut SlabLease, usize) -> bool,
    ),
    ("shim_slab_trait_consume", shim_slab_trait_consume),
  ] {
    let mut lease = slab_lease_of(pool, len, heap);
    let consumed = consume(black_box(&mut lease), black_box(n));
    expect(shim, consumed == (n <= len));
  }

  for (shim, compact) in [
    (
      "shim_slab_compact",
      shim_slab_compact as fn(&mut SlabLease) -> usize,
    ),
    ("shim_slab_trait_compact", shim_slab_trait_compact),
  ] {
    let mut lease = slab_lease_of(pool, len, heap);
    lease.consume(len / 2).expect("half the data is within it");
    let left = compact(black_box(&mut lease));
    expect(shim, left == capacity - (len - len / 2));
  }

  for (shim, clear) in [
    (
      "shim_slab_clear",
      shim_slab_clear as fn(&mut SlabLease) -> usize,
    ),
    ("shim_slab_trait_clear", shim_slab_trait_clear),
  ] {
    let mut lease = slab_lease_of(pool, len, heap);
    let left = clear(black_box(&mut lease));
    expect(shim, left == capacity && lease.is_empty());
  }

  for (shim, relocate) in [
    (
      "shim_slab_relocate",
      shim_slab_relocate as fn(SlabLease, usize) -> usize,
    ),
    ("shim_slab_trait_relocate", shim_slab_trait_relocate),
  ] {
    let lease = slab_lease_of(pool, len, heap);
    let after = relocate(black_box(lease), black_box(n));
    expect(shim, relocated(capacity, after));
  }

  let (handed_over, data) = shim_slab_into_vec(black_box(slab_lease_of(pool, len, heap)));
  expect("shim_slab_into_vec", handed_over == heap && data == len);

  calls
}

/// Calls `shim_slab_resolve` on the default configuration, on a valid
/// explicit list, prefaulted and locked too, and on one configuration for each
/// `BuildError` that `resolve` returns on this target. What resolves is built,
/// and its footprint is taken. Returns the number of calls.
fn call_slab_resolve(wrong: &mut Vec<String>) -> usize {
  let nine = [ClassSpec::new(4096, 1); 9];
  let two =
    PoolConfig::new().with_classes(&[ClassSpec::new(4096, 8), ClassSpec::at_least(5000, 4)]);
  let mut cases = vec![
    ("the default classes", PoolConfig::new(), 4),
    ("a valid explicit list", two, 2),
    ("a prefault", two.with_prefault(true), 2),
    ("a lock", two.with_lock(true), 2),
    ("NoClasses", PoolConfig::new().with_classes(&[]), 0),
    ("TooManyClasses", PoolConfig::new().with_classes(&nine), 0),
    ("SlotAlign", PoolConfig::new().with_slot_align(3000), 0),
    (
      "SlotSize",
      PoolConfig::new().with_classes(&[ClassSpec::new(0, 1)]),
      0,
    ),
    (
      "SlotNotAligned",
      PoolConfig::new().with_classes(&[ClassSpec::new(5000, 1)]),
      0,
    ),
    (
      "SlotCount",
      PoolConfig::new().with_classes(&[ClassSpec::new(4096, 0)]),
      0,
    ),
    (
      "ClassOrder",
      PoolConfig::new().with_classes(&[ClassSpec::new(8192, 1), ClassSpec::new(4096, 1)]),
      0,
    ),
  ];
  // On a 64-bit target every arena that `resolve` lets through fits a
  // `Layout`, so `ArenaTooLarge` has a configuration only on 32-bit ones.
  cases.extend(cfg!(target_pointer_width = "32").then(|| {
    (
      "ArenaTooLarge",
      PoolConfig::new().with_classes(&[ClassSpec::new(1 << 20, 4096)]),
      0,
    )
  }));
  for (name, config, classes) in &cases {
    // Each configuration that resolves is also built and dropped. A lock can
    // be refused, by the target or by the process's limit.
    if let Ok(resolved) = config.resolve() {
      let built = shim_slab_build(black_box(&resolved));
      let expected = match LocalSlabPool::from_resolved(&resolved) {
        Ok(_) => *classes,
        Err(_) => 0,
      };
      if built != expected {
        wrong.push(format!(
          "shim_slab_build: {name}: {built} classes, expected {expected}"
        ));
      }
      // The arenas, two bytes for each slot, and one small block besides.
      let known: usize = resolved
        .classes()
        .iter()
        .map(|spec| {
          let slots = usize::from(spec.slots());
          let size = usize::try_from(spec.slot_size()).expect("a slot size fits a usize here");
          (size * slots).next_multiple_of(resolved.arena_align()) + 2 * slots
        })
        .sum();
      let footprint = shim_slab_footprint(black_box(&resolved));
      if !(known..known + 4096).contains(&footprint) {
        wrong.push(format!(
          "shim_slab_footprint: {name}: {footprint} bytes, of which {known} are known"
        ));
      }
    }
    let resolved = shim_slab_resolve(black_box(config));
    let expected = config.resolve().map_or(0, |config| config.classes().len());
    if resolved != *classes || resolved != expected {
      wrong.push(format!(
        "shim_slab_resolve: {name}: {resolved} classes, expected {classes}"
      ));
    }
  }
  cases.len()
}

/// Calls every `ScratchSlab` shim across `len` and `(a, b)` sizes, with and
/// without the wipe. Returns the number of calls.
fn call_every_scratch_shim(wrong: &mut Vec<String>) -> usize {
  let mut calls = 0_usize;
  let mut expect = |shim: &str, holds: bool| {
    calls += 1;
    if !holds {
      wrong.push(shim.to_owned());
    }
  };

  for len in [0_usize, 64, 4096] {
    expect("shim_scratch_new", shim_scratch_new(black_box(len)) == len);
    for wipe in [false, true] {
      let mut slab = ScratchSlab::new(len)
        .expect("scratch builds")
        .with_wipe(wipe);
      expect(
        "shim_scratch_len",
        shim_scratch_len(black_box(&slab)) == len,
      );
      expect(
        "shim_scratch_is_empty",
        shim_scratch_is_empty(black_box(&slab)) == (len == 0),
      );
      expect(
        "shim_scratch_get_mut",
        shim_scratch_get_mut(black_box(&mut slab), black_box(0x42)) == len,
      );

      for (a, b) in [(0_usize, 0_usize), (16, 32), (64, 1), (5000, 16)] {
        let mut s = ScratchSlab::new(len)
          .expect("scratch builds")
          .with_wipe(wipe);
        let expected_a = if a <= len { a } else { 0 };
        let rem_after_a = len - expected_a;
        let expected_b = if b <= rem_after_a { b } else { 0 };
        expect(
          "shim_scratch_take",
          shim_scratch_take(black_box(&mut s), black_box(a), black_box(b))
            == expected_a + expected_b,
        );
        expect(
          "shim_scratch_remaining",
          shim_scratch_remaining(black_box(&mut s), black_box(a)) == rem_after_a,
        );
      }

      expect(
        "shim_scratch_try_borrow",
        shim_scratch_try_borrow(black_box(&slab)) == len,
      );
      expect("shim_scratch_busy", shim_scratch_busy(black_box(&slab)));

      {
        let mut guard = slab.try_borrow().expect("slab is unborrowed");
        let (g_len, g_first) = shim_scratch_guard_deref(black_box(&guard));
        let expected_first = if len > 0 && !wipe { 0x42 } else { 0 };
        expect(
          "shim_scratch_guard_deref",
          g_len == len && g_first == expected_first,
        );
        expect(
          "shim_scratch_guard_deref_mut",
          shim_scratch_guard_deref_mut(black_box(&mut guard), black_box(0x77)) == len,
        );
        let rem = if 32 <= len { len - 32 } else { len };
        expect(
          "shim_scratch_guard_scope",
          shim_scratch_guard_scope(black_box(&mut guard), black_box(32)) == rem,
        );
      }

      expect(
        "shim_scratch_drop",
        shim_scratch_drop(black_box(slab), black_box(wipe)) == len,
      );
    }
  }

  calls
}

/// Calls every `LocalVecCache` and `InFlightVec` shim across valid/invalid
/// configs, cache hits/misses, all four `Recycled` outcomes, and empty-`Vec`
/// in-flight operations. Returns the number of calls.
fn call_every_vec_cache_shim(wrong: &mut Vec<String>) -> usize {
  let mut calls = 0_usize;
  let mut expect = |shim: &str, holds: bool| {
    calls += 1;
    if !holds {
      wrong.push(shim.to_owned());
    }
  };

  expect(
    "shim_vec_cache_new bad",
    shim_vec_cache_new(black_box(VecCacheConfig::new(0, 64))) == usize::MAX,
  );
  expect(
    "shim_vec_cache_new ok",
    shim_vec_cache_new(black_box(VecCacheConfig::new(2, 64))) == 2,
  );

  for zeroize in [false, true] {
    let cfg = VecCacheConfig::new(2, 64)
      .with_max_capacity(128)
      .with_zeroize_on_return(zeroize);
    let cache = LocalVecCache::new(cfg).expect("vec cache builds");
    expect(
      "shim_vec_cache_config",
      shim_vec_cache_config(black_box(&cache)) == (2, 64, 128, zeroize),
    );
    expect(
      "shim_vec_cache_accept_max",
      shim_vec_cache_accept_max(black_box(&cache)) >= 128,
    );
    expect(
      "shim_vec_cache_stats initial",
      shim_vec_cache_stats(black_box(&cache)) == (2, 0, 0, 0, 0),
    );

    // Pop twice (each frees its own block when dropped inside the shim), then
    // miss once.
    expect(
      "shim_vec_cache_take hit1",
      shim_vec_cache_take(black_box(&cache)) >= 64,
    );
    expect(
      "shim_vec_cache_take hit2",
      shim_vec_cache_take(black_box(&cache)) >= 64,
    );
    expect(
      "shim_vec_cache_take miss",
      shim_vec_cache_take(black_box(&cache)) == usize::MAX,
    );

    let small = Vec::with_capacity(32);
    expect(
      "shim_vec_cache_recycle undersized",
      shim_vec_cache_recycle(black_box(&cache), black_box(small)) == 2,
    );
    let big = Vec::with_capacity(512);
    expect(
      "shim_vec_cache_recycle oversized",
      shim_vec_cache_recycle(black_box(&cache), black_box(big)) == 3,
    );

    let mut cached_a = Vec::with_capacity(64);
    cached_a.extend_from_slice(b"abc");
    expect(
      "shim_vec_cache_recycle cached1",
      shim_vec_cache_recycle(black_box(&cache), black_box(cached_a)) == 0,
    );
    let cached_b = Vec::with_capacity(96);
    expect(
      "shim_vec_cache_recycle cached2",
      shim_vec_cache_recycle(black_box(&cache), black_box(cached_b)) == 0,
    );
    let full = Vec::with_capacity(64);
    expect(
      "shim_vec_cache_recycle full",
      shim_vec_cache_recycle(black_box(&cache), black_box(full)) == 1,
    );

    expect(
      "shim_vec_cache_stats after",
      shim_vec_cache_stats(black_box(&cache)) == (2, 1, 1, 1, 1),
    );
    expect(
      "shim_vec_cache_drop",
      shim_vec_cache_drop(black_box(cache)) == 2,
    );
  }

  let empty: Vec<u8> = Vec::new();
  let empty_ptr = empty.as_ptr().addr();
  let held = shim_in_flight_new(black_box(empty));
  expect(
    "shim_in_flight_as_ptr",
    shim_in_flight_as_ptr(black_box(&held)) == empty_ptr,
  );
  expect(
    "shim_in_flight_len",
    shim_in_flight_len(black_box(&held)) == 0,
  );
  expect(
    "shim_in_flight_is_empty",
    shim_in_flight_is_empty(black_box(&held)),
  );
  let recovered = shim_in_flight_complete(black_box(held));
  expect(
    "shim_in_flight_complete",
    recovered.is_empty() && recovered.as_ptr().addr() == empty_ptr,
  );
  let held_drop = shim_in_flight_new(black_box(recovered));
  expect(
    "shim_in_flight_drop",
    shim_in_flight_drop(black_box(held_drop)) == 0,
  );

  calls
}

/// With `--list`, prints every shim's name and exits. Otherwise calls every
/// shim over pools with and without the wipe, at the default limit and at a
/// small one, over leases of several lengths and over sizes on both sides of
/// each edge; the slab's also under `Never` and `OversizeAndExhausted`, over
/// slab-backed and heap-backed leases; and fails if any shim answers wrong.
fn main() -> ExitCode {
  if std::env::args().nth(1).as_deref() == Some("--list") {
    for name in SHIMS {
      println!("{name}");
    }
    return ExitCode::SUCCESS;
  }

  #[cfg(feature = "lie")]
  black_box(shim_lie(black_box(b"x")));

  let (mut calls, mut wrong) = (0_usize, Vec::new());
  for zeroize in [false, true] {
    for max_len in [DEFAULT_MAX_HEAP_LEN, 4096] {
      let pool = HeapBufPool::new()
        .with_zeroize_on_return(zeroize)
        .with_max_len(max_len);
      let limit = usize::try_from(max_len).expect("a u32 limit fits a usize here");
      for len in [0, 1, 100, 256, 1000] {
        for n in [0, 1, 7, 255, 256, 257, 4096, 4097, 5000, 100_000] {
          calls += call_every_shim(&pool, limit, len, n, &mut wrong);
        }
      }
    }
  }

  calls += call_slab_resolve(&mut wrong);
  let eight = LocalSlabPool::new(PoolConfig::new().with_classes(&EIGHT_CLASSES))
    .expect("eight classes of one slot build");
  let other: Vec<SizeClass> = eight.classes().map(|(class, _)| class).collect();
  for zeroize in [false, true] {
    for fallback in [HeapFallback::Never, HeapFallback::OversizeAndExhausted] {
      for max_heap_len in [DEFAULT_MAX_HEAP_LEN, 4096] {
        let config = PoolConfig::new()
          .with_zeroize_on_return(zeroize)
          .with_heap_fallback(fallback)
          .with_max_heap_len(max_heap_len);
        let pool = LocalSlabPool::new(config).expect("the default classes build");
        let policy = Policy {
          never: fallback == HeapFallback::Never,
          max_heap_len: usize::try_from(max_heap_len).expect("a u32 limit fits a usize here"),
          zeroize,
        };
        for len in [0, 1, 100, 4096] {
          for heap in [false, true] {
            // `Never` serves no heap lease.
            if heap && policy.never {
              continue;
            }
            for n in [
              0,
              1,
              7,
              4095,
              4096,
              4097,
              16_384,
              262_144,
              262_145,
              100_000_000,
            ] {
              calls += call_every_slab_shim(&pool, &policy, &other, len, heap, n, &mut wrong);
            }
          }
        }
        // A lease that holds its pool's last `Rc`: its return also frees the
        // arenas, through the `Rc`'s drop.
        let lone = LocalSlabPool::new(config).expect("the default classes build");
        let lease = lone.checkout(100).expect("class 0 has a free slot");
        drop(lone);
        calls += 1;
        if shim_slab_return(black_box(lease)) != 0 {
          wrong.push(format!(
            "shim_slab_return of the last handle: zeroize {zeroize}, max_heap_len {max_heap_len}"
          ));
        }
      }
    }
  }

  calls += call_every_scratch_shim(&mut wrong);
  calls += call_every_vec_cache_shim(&mut wrong);

  println!(
    "{} shims, {calls} calls: {} answer(s) wrong",
    SHIMS.len(),
    wrong.len()
  );
  for line in &wrong {
    eprintln!("{line}");
  }
  if wrong.is_empty() {
    ExitCode::SUCCESS
  } else {
    ExitCode::FAILURE
  }
}
