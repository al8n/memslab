//! The slab pool against its models (design §6.1): the pool model of
//! `support/pool_model.rs` over scripts of pool and window operations, trims
//! among them (§6.1's P1 to P4, P6, P7 and P11), the window model of
//! `support/window_model.rs`, shared with the heap lease (§6.1's P10), and the
//! checkout capacity (§6.1's P5).
#![cfg(any(feature = "std", feature = "alloc"))]

#[path = "support/pool_model.rs"]
mod pool_model;
#[path = "support/window_model.rs"]
mod window_model;

use std::{collections::VecDeque, rc::Rc};

use memslab::{
  CheckoutError, ClassSpec, HeapBufPool, HeapFallback, LocalSlabPool, PoolConfig, SharedLease,
  SizeClass, SlabLease,
};
use pool_model::{Expect, PoolModel, check_window};
use proptest::prelude::*;
use window_model::{Model, Op as WindowOp};

/// The pool under test, as `(slot size, slots)`.
const CLASSES: [(usize, u16); 3] = [(4096, 2), (8192, 2), (16384, 1)];

/// A pool whose `SizeClass` 3 the pool under test lacks.
const FOUR_CLASSES: [ClassSpec; 4] = [
  ClassSpec::new(4096, 1),
  ClassSpec::new(8192, 1),
  ClassSpec::new(12288, 1),
  ClassSpec::new(16384, 1),
];

/// The most leases a script holds at once, and the most readers of shared ones.
const MAX_LIVE: usize = 8;

/// Whether a trim gives memory back in this build: the arenas are mapped, or
/// miri runs what stands in for the system call.
const TRIMS: bool = cfg!(any(
  miri,
  all(
    feature = "std",
    target_os = "linux",
    not(memslab_heap_arenas)
  )
));

/// One step of a pool script. A lease index is taken modulo the live count.
#[derive(Clone, Debug)]
enum Op {
  Checkout(usize),
  CheckoutClass(usize),
  CheckoutSlot(usize),
  /// A trim that keeps this many free slots of each class.
  Trim(u16),
  /// A window operation of the shared window harness; its `Relocate` goes through the
  /// pool model, since it may check out and return slots.
  Window(usize, WindowOp),
  IntoVec(usize),
  ToVec(usize),
  Drop(usize),
  /// Shares a lease with readers, of which this makes the first.
  Share(usize),
  /// One more reader beside this one.
  Read(usize),
  DropReader(usize),
  ClonePool,
  DropPool,
}

fn op() -> impl Strategy<Value = Op> {
  prop_oneof![
    3 => (0_usize..=70_000).prop_map(Op::Checkout),
    2 => (0_usize..4).prop_map(Op::CheckoutClass),
    1 => (0_usize..4).prop_map(Op::CheckoutSlot),
    2 => (0_u16..3).prop_map(Op::Trim),
    8 => (any::<usize>(), window_model::op()).prop_map(|(k, op)| Op::Window(k, op)),
    1 => any::<usize>().prop_map(Op::IntoVec),
    1 => any::<usize>().prop_map(Op::ToVec),
    2 => any::<usize>().prop_map(Op::Drop),
    2 => any::<usize>().prop_map(Op::Share),
    2 => any::<usize>().prop_map(Op::Read),
    3 => any::<usize>().prop_map(Op::DropReader),
    1 => Just(Op::ClonePool),
    1 => Just(Op::DropPool),
  ]
}

fn fallback() -> impl Strategy<Value = HeapFallback> {
  prop_oneof![
    Just(HeapFallback::Never),
    Just(HeapFallback::Oversize),
    Just(HeapFallback::OversizeAndExhausted),
  ]
}

/// A live lease, its window as the model has it, and its slot.
struct Live {
  lease: SlabLease,
  model: Model,
  slot: Option<(usize, u16)>,
}

/// A reader of a lease that was shared.
#[derive(Clone)]
struct Reader {
  shared: SharedLease,
  /// All readers of one lease have one of these, so its `Rc` counts them as the pool
  /// has to.
  of: Rc<Shared>,
}

/// A lease that was shared, as it was then.
struct Shared {
  data: Vec<u8>,
  start: usize,
  cap: usize,
  slot: (usize, u16),
}

fn slot_of(lease: &SlabLease) -> Option<(usize, u16)> {
  lease.slot().map(|(class, id)| (class.index(), id.get()))
}

fn live(lease: SlabLease) -> Live {
  Live {
    slot: slot_of(&lease),
    model: Model {
      data: VecDeque::new(),
      head: 0,
      cap: lease.capacity(),
    },
    lease,
  }
}

/// A lease a checkout gave, in the model's terms.
fn observed(lease: &SlabLease) -> Expect {
  match slot_of(lease) {
    Some((class, id)) => Expect::Slab {
      class,
      id,
      cap: lease.capacity(),
    },
    None => Expect::Heap {
      cap: lease.capacity(),
    },
  }
}

/// A refusal, in the model's terms.
fn refusal(refused: CheckoutError) -> Expect {
  match refused {
    CheckoutError::Oversize(payload) => Expect::Oversize {
      requested: payload.requested(),
      limit: payload.limit(),
    },
    CheckoutError::Exhausted(class) => Expect::Exhausted {
      class: class.index(),
    },
    CheckoutError::NoSuchClass(class) => Expect::NoSuchClass {
      class: class.index(),
    },
    other => panic!("a refusal the model never predicts: {other}"),
  }
}

/// `relocate(min_len)` on the lease at `index`, against both models.
fn relocate(
  leases: &mut Vec<Live>,
  index: usize,
  min_len: usize,
  model: &mut PoolModel,
) -> Result<(), TestCaseError> {
  let Live {
    lease,
    model: mut window,
    slot,
  } = leases.remove(index);
  let needed = min_len.max(window.data.len());
  if needed <= window.cap {
    // With the room, it compacts in place (§2.6).
    let moved = match lease.relocate(min_len) {
      Ok(moved) => moved,
      Err(refused) => {
        return Err(TestCaseError::fail(format!(
          "in-place relocate: {}",
          refused.error()
        )));
      }
    };
    prop_assert_eq!(slot_of(&moved), slot);
    window.head = 0;
    leases.insert(
      index,
      Live {
        lease: moved,
        model: window,
        slot,
      },
    );
    return Ok(());
  }
  // The new lease is checked out before the old one returns its slot.
  let expected = model.checkout(needed);
  match lease.relocate(min_len) {
    Ok(moved) => {
      prop_assert_eq!(observed(&moved), expected);
      // The old lease dropped inside `relocate`, after the checkout, so its
      // slot is back on top.
      model.give_back(slot);
      window.head = 0;
      window.cap = moved.capacity();
      leases.insert(
        index,
        Live {
          slot: slot_of(&moved),
          model: window,
          lease: moved,
        },
      );
    }
    Err(refused) => {
      // §6.1's P7: the refusal hands the lease back untouched.
      prop_assert_eq!(refusal(refused.error()), expected);
      leases.insert(
        index,
        Live {
          lease: refused.into_lease(),
          model: window,
          slot,
        },
      );
    }
  }
  Ok(())
}

/// Every invariant the script checks after each operation.
fn invariants(
  handles: &[LocalSlabPool],
  leases: &[Live],
  readers: &[Reader],
  model: &PoolModel,
  classes: &[SizeClass],
) -> Result<(), TestCaseError> {
  for (index, live) in leases.iter().enumerate() {
    check_window(
      &live.lease,
      &live.model.data,
      live.model.head,
      live.model.cap,
    )
    .map_err(|why| TestCaseError::fail(format!("lease {index}: {why}")))?;
    prop_assert_eq!(slot_of(&live.lease), live.slot);
  }
  // §6.1's P3: leases never overlap, and every lease of a class sits at
  // `base + id * size` of one base.
  let mut bases = [None; CLASSES.len()];
  for (index, a) in leases.iter().enumerate() {
    let start = a.lease.as_ptr().addr();
    if let Some((class, id)) = a.slot {
      let base = start - usize::from(id) * model.size(class);
      match bases[class] {
        Some(known) => prop_assert_eq!(known, base),
        None => bases[class] = Some(base),
      }
    }
    for b in &leases[index + 1..] {
      let other = b.lease.as_ptr().addr();
      prop_assert!(
        start + a.model.cap <= other || other + b.model.cap <= start,
        "two leases overlap"
      );
    }
    for Reader { of, .. } in readers {
      prop_assert!(
        start + a.model.cap <= of.start || of.start + of.cap <= start,
        "a lease overlaps with a slot that is read"
      );
    }
  }
  for (index, reader) in readers.iter().enumerate() {
    prop_assert!(
      reader.shared.data() == reader.of.data,
      "reader {index}: other bytes"
    );
  }
  if let Some(pool) = handles.first() {
    for (index, &class) in classes.iter().take(CLASSES.len()).enumerate() {
      let stats = pool.stats(class).expect("the pool has this class");
      prop_assert_eq!(
        (stats.free(), stats.fallbacks()),
        (model.free(index), model.fallbacks(index))
      );
    }
    prop_assert_eq!(pool.oversize_fallbacks(), model.oversize());
  }
  Ok(())
}

/// A checkout's result against the model's prediction. A lease goes live; a
/// refusal changes nothing, which the invariants then check.
fn take(
  leases: &mut Vec<Live>,
  got: Result<SlabLease, CheckoutError>,
  expected: Expect,
) -> Result<(), TestCaseError> {
  match got {
    Ok(lease) => {
      prop_assert_eq!(observed(&lease), expected);
      leases.push(live(lease));
    }
    Err(refused) => prop_assert_eq!(refusal(refused), expected),
  }
  Ok(())
}

/// Runs `ops` against a pool of `CLASSES` and the pool model.
fn pool_case(
  fallback: HeapFallback,
  max_heap_len: u32,
  zeroize: bool,
  ops: &[Op],
) -> Result<(), TestCaseError> {
  let specs = CLASSES.map(|(size, slots)| ClassSpec::new(size as u32, slots));
  let config = PoolConfig::new()
    .with_classes(&specs)
    .with_heap_fallback(fallback)
    .with_max_heap_len(max_heap_len)
    .with_zeroize_on_return(zeroize);
  let mut handles = vec![LocalSlabPool::new(config).expect("the classes build")];
  let names = LocalSlabPool::new(PoolConfig::new().with_classes(&FOUR_CLASSES))
    .expect("the four classes build");
  let classes: Vec<SizeClass> = names.classes().map(|(class, _)| class).collect();
  let mut model = PoolModel::new(&CLASSES, fallback, max_heap_len as usize);
  let mut leases: Vec<Live> = Vec::new();
  let mut readers: Vec<Reader> = Vec::new();
  for op in ops {
    match op {
      Op::Checkout(min_len) => {
        // After the last handle drops, checkouts are skipped.
        if let Some(pool) = handles.first()
          && leases.len() < MAX_LIVE
        {
          let expected = model.checkout(*min_len);
          take(&mut leases, pool.checkout(*min_len), expected)?;
        }
      }
      Op::CheckoutClass(index) => {
        if let Some(pool) = handles.first()
          && leases.len() < MAX_LIVE
        {
          let expected = model.checkout_class(*index);
          take(&mut leases, pool.checkout_class(classes[*index]), expected)?;
        }
      }
      Op::CheckoutSlot(index) => {
        if let Some(pool) = handles.first()
          && leases.len() < MAX_LIVE
        {
          let expected = model.checkout_slot(*index);
          let got = pool.checkout_slot(classes[*index]);
          prop_assert_eq!(got.as_ref().map(observed), expected);
          leases.extend(got.map(live));
        }
      }
      Op::Trim(keep) => {
        if let Some(pool) = handles.first() {
          let expected = if TRIMS {
            model.trim(*keep, pool.arena_align())
          } else {
            (0, 0)
          };
          let trimmed = pool.trim(*keep);
          prop_assert_eq!((trimmed.slots(), trimmed.bytes()), expected);
        }
      }
      Op::Window(k, window_op) => {
        if leases.is_empty() {
          continue;
        }
        let index = k % leases.len();
        if let WindowOp::Relocate(min_len) = window_op {
          relocate(&mut leases, index, *min_len, &mut model)?;
        } else {
          let Live {
            lease,
            model: mut window,
            slot,
          } = leases.remove(index);
          let lease = window_model::step(lease, &mut window, window_op, &|_| None)?;
          leases.insert(
            index,
            Live {
              lease,
              model: window,
              slot,
            },
          );
        }
      }
      Op::IntoVec(k) => {
        if leases.is_empty() {
          continue;
        }
        let index = k % leases.len();
        let Live {
          lease,
          model: window,
          slot,
        } = leases.remove(index);
        let data: Vec<u8> = window.data.iter().copied().collect();
        match lease.into_vec() {
          Ok(handed_over) => {
            prop_assert!(slot.is_none(), "a slab lease handed its buffer over");
            prop_assert_eq!(&handed_over, &data);
            prop_assert_eq!(handed_over.capacity(), window.cap);
          }
          Err(lease) => {
            prop_assert!(
              slot.is_some(),
              "a heap lease refused to hand its buffer over"
            );
            leases.insert(
              index,
              Live {
                lease,
                model: window,
                slot,
              },
            );
          }
        }
      }
      Op::ToVec(k) => {
        if leases.is_empty() {
          continue;
        }
        let live = &leases[k % leases.len()];
        let data: Vec<u8> = live.model.data.iter().copied().collect();
        prop_assert_eq!(live.lease.to_vec().expect("the copy is allocated"), data);
      }
      Op::Drop(k) => {
        if leases.is_empty() {
          continue;
        }
        let live = leases.remove(k % leases.len());
        let slot = live.slot;
        drop(live);
        model.give_back(slot);
      }
      Op::Share(k) => {
        if leases.is_empty() || readers.len() == MAX_LIVE {
          continue;
        }
        let index = k % leases.len();
        let Live {
          lease,
          model: window,
          slot,
        } = leases.remove(index);
        let start = lease.as_ptr().addr();
        match (lease.into_shared(), slot) {
          (Ok(shared), Some(slot)) => readers.push(Reader {
            shared,
            of: Rc::new(Shared {
              data: window.data.into(),
              start,
              cap: window.cap,
              slot,
            }),
          }),
          (Err(lease), None) => leases.insert(
            index,
            Live {
              lease,
              model: window,
              slot,
            },
          ),
          (shared, _) => prop_assert!(false, "shared: {}, slot: {slot:?}", shared.is_ok()),
        }
      }
      Op::Read(k) => {
        if !readers.is_empty() && readers.len() < MAX_LIVE {
          readers.push(readers[k % readers.len()].clone());
        }
      }
      Op::DropReader(k) => {
        if readers.is_empty() {
          continue;
        }
        let Reader { shared, of } = readers.remove(k % readers.len());
        drop(shared);
        // The last one gives the slot back.
        model.give_back(Rc::into_inner(of).map(|of| of.slot));
      }
      Op::ClonePool => {
        if let Some(pool) = handles.first() {
          handles.push(pool.clone());
        }
      }
      Op::DropPool => {
        handles.pop();
      }
    }
    invariants(&handles, &leases, &readers, &model, &classes)?;
  }
  Ok(())
}

proptest! {
  #[test]
  fn slab_pool_matches_the_model(
    fallback in fallback(),
    max_heap_len in prop::sample::select(vec![0_u32, 4095, 4096, 8192, 65_536]),
    zeroize in any::<bool>(),
    ops in prop::collection::vec(op(), 1..=64),
  ) {
    pool_case(fallback, max_heap_len, zeroize, &ops)?;
  }

  /// §6.1's P10: one script of window operations, against the slab pool, the heap
  /// pool and the window model. The slab pool's ceiling is
  /// `max(262_144, 65_536)`.
  #[test]
  fn slab_window_matches_the_window_model(
    first in 0_usize..=1024,
    ops in prop::collection::vec(window_model::op(), 1..=64),
  ) {
    let slab = LocalSlabPool::new(PoolConfig::new().with_max_heap_len(65_536))
      .expect("the default classes build");
    window_model::run(&slab, 262_144, first, &ops, &|n| (n > 262_144).then_some((n, 262_144)))?;
    let heap = HeapBufPool::new().with_max_len(65_536);
    window_model::run(&heap, 65_536, first, &ops, &|n| (n > 65_536).then_some((n, 65_536)))?;
  }

  /// §6.1's P5: the smallest class that holds `min_len`, and above every class a
  /// heap lease of exactly `min_len`.
  #[test]
  fn checkout_capacity_is_at_least_the_request(min_len in 0_usize..=400_000) {
    let pool = LocalSlabPool::new(PoolConfig::new()).expect("the default classes build");
    let lease = pool.checkout(min_len).expect("the default pool serves it");
    match [4096_usize, 16_384, 65_536, 262_144].into_iter().find(|&size| min_len <= size) {
      Some(size) => {
        prop_assert_eq!(lease.capacity(), size);
        prop_assert!(!lease.is_heap());
      }
      None => {
        prop_assert_eq!(lease.capacity(), min_len);
        prop_assert!(lease.is_heap());
      }
    }
  }
}
