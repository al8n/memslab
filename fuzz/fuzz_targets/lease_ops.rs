//! `LocalSlabPool` and `SlabLease` against the pool model of
//! `tests/support/pool_model.rs`, over scripts libFuzzer writes.
//!
//! Byte 0's bit 0 turns the wipe on, and its bits 1 and 2 pick the fallback:
//! 0 `Never`, 1 `Oversize`, 2 or 3 `OversizeAndExhausted`. Byte 1's low 3
//! bits pick `max_heap_len` from `[0, 4095, 4096, 8192, 16384, 32768, 65536,
//! 16 << 20]`. The pool is `[new(4096, 2), new(8192, 2), new(16384, 1)]`; a
//! second pool, of four classes, supplies the `SizeClass` values, so index 3
//! is `NoSuchClass` in the first.
//!
//! Every 3 bytes after them are one operation, `[opcode, lo, hi]`, with
//! `arg = u16::from_le_bytes([lo, hi])`, on the lease at
//! `(opcode >> 4) % live` of at most 8 live leases. Leases are acted on, and
//! returned, by index, so the free stacks leave their sorted states.
//!
//! | `opcode & 15` | Operation |
//! |---|---|
//! | 0 | `checkout(arg)`, which pushes the new lease |
//! | 1 | `checkout_class` of class `arg % 4`, or `checkout_slot` with bit 2 of `arg` set |
//! | 2 | `extend_from_slice` of `arg` bytes |
//! | 3 | `min(arg, spare_len)` bytes written into the spare, then `commit` |
//! | 4 | `fill_with`, returning a prefix of `min(arg, spare_len)` bytes |
//! | 5 | `fill_with`, returning a detached `&mut []` |
//! | 6 | `fill_with`, returning an error |
//! | 7 | `consume(arg)` |
//! | 8 | `compact()` |
//! | 9 | `clear()` |
//! | 10 | `relocate(arg)` |
//! | 11 | `into_vec()`: heap-backed, compared and gone; slab-backed, back unchanged. With bit 0 of `arg` set `into_shared()`: slab-backed, a reader; heap-backed, back unchanged |
//! | 12 | `to_vec()`, compared. With bit 0 of `arg` set, one more reader beside reader `(arg >> 1) % readers`, of at most 8 |
//! | 13 | a drop of the lease. With bit 0 of `arg` set, a drop of reader `(arg >> 1) % readers` |
//! | 14 | an overwrite through `data_mut()` |
//! | 15 | `arg` odd: `trim((arg >> 1) % 4)`. Even: a drop of the pool handle; later checkouts and trims are skipped |
//!
//! After each operation, the harness first folds every byte of the acted-on
//! lease's `data()` through `black_box`, so a read past the window reaches
//! AddressSanitizer, and only then compares every lease, every reader, and, while
//! the handle lives, the statistics, with the model.
//!
//! The over-read canary's seed is `00 00 | 00 00 40 | 02 00 40`: no wipe,
//! `Never`, `checkout(16384)`, which is class 2's one slot, the last of its
//! arena, then an extend of 16384 bytes, which fills the window.
#![no_main]

#[path = "../../tests/support/pool_model.rs"]
mod pool_model;

use std::{collections::VecDeque, hint::black_box, rc::Rc};

use libfuzzer_sys::fuzz_target;
use memslab::{
  CheckoutError, ClassSpec, FillError, HeapFallback, LeaseError, LocalSlabPool, PoolConfig,
  SharedLease, SizeClass, SlabLease,
};
use pool_model::{Expect, PoolModel, check_window};

/// The pool under test, as `(slot size, slots)`.
const CLASSES: [(usize, u16); 3] = [(4096, 2), (8192, 2), (16384, 1)];

/// The pool that supplies `SizeClass` values; its index 3 is not the first's.
const NAMES: [ClassSpec; 4] = [
  ClassSpec::new(4096, 1),
  ClassSpec::new(8192, 1),
  ClassSpec::new(12288, 1),
  ClassSpec::new(16384, 1),
];

const MAX_HEAP_LENS: [u32; 8] = [0, 4095, 4096, 8192, 16384, 32768, 65536, 16 << 20];

/// The most leases a script holds at once, and the most readers of shared ones.
const MAX_LIVE: usize = 8;

/// A live lease, and its window as the model has it.
struct Live {
  lease: SlabLease,
  data: VecDeque<u8>,
  head: usize,
  cap: usize,
  slot: Option<(usize, u16)>,
}

impl Live {
  fn new(lease: SlabLease) -> Self {
    Live {
      slot: slot_of(&lease),
      data: VecDeque::new(),
      head: 0,
      cap: lease.capacity(),
      lease,
    }
  }

  fn spare(&self) -> usize {
    self.cap - self.head - self.data.len()
  }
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

/// `n` bytes counting up from `seed`, wrapping.
fn pattern(n: usize, seed: u8) -> Vec<u8> {
  (0..n).map(|i| seed.wrapping_add(i as u8)).collect()
}

/// A checkout's result against the model's prediction; a lease goes live.
fn take(
  live: &mut Vec<Live>,
  got: Result<SlabLease, CheckoutError>,
  expected: Expect,
) -> Option<usize> {
  match got {
    Ok(lease) => {
      assert_eq!(observed(&lease), expected);
      live.push(Live::new(lease));
      Some(live.len() - 1)
    }
    Err(refused) => {
      assert_eq!(refusal(refused), expected);
      None
    }
  }
}

/// `relocate(min_len)` on the lease at `index`, against both models.
fn relocate(live: &mut Vec<Live>, index: usize, min_len: usize, model: &mut PoolModel) {
  let Live {
    lease,
    data,
    head,
    cap,
    slot,
  } = live.remove(index);
  let needed = min_len.max(data.len());
  if needed <= cap {
    let moved = lease
      .relocate(min_len)
      .expect("a lease with the room relocates in place");
    assert_eq!(slot_of(&moved), slot);
    live.insert(
      index,
      Live {
        lease: moved,
        data,
        head: 0,
        cap,
        slot,
      },
    );
    return;
  }
  let expected = model.checkout(needed);
  match lease.relocate(min_len) {
    Ok(moved) => {
      assert_eq!(observed(&moved), expected);
      model.give_back(slot);
      live.insert(
        index,
        Live {
          slot: slot_of(&moved),
          cap: moved.capacity(),
          lease: moved,
          data,
          head: 0,
        },
      );
    }
    Err(refused) => {
      assert_eq!(refusal(refused.error()), expected);
      live.insert(
        index,
        Live {
          lease: refused.into_lease(),
          data,
          head,
          cap,
          slot,
        },
      );
    }
  }
}

/// Every lease's window and slot, every reader's bytes, the disjointness of their
/// memory, and, while the handle lives, the statistics, against the model.
fn check(
  live: &[Live],
  readers: &[Reader],
  model: &PoolModel,
  pool: Option<&LocalSlabPool>,
  classes: &[SizeClass],
) {
  let mut bases = [None; CLASSES.len()];
  for (index, a) in live.iter().enumerate() {
    if let Err(why) = check_window(&a.lease, &a.data, a.head, a.cap) {
      panic!("lease {index}: {why}");
    }
    assert_eq!(slot_of(&a.lease), a.slot);
    let start = a.lease.as_ptr().addr();
    if let Some((class, id)) = a.slot {
      let base = start - usize::from(id) * model.size(class);
      assert_eq!(
        *bases[class].get_or_insert(base),
        base,
        "class {class}'s slots share one base"
      );
    }
    for b in &live[index + 1..] {
      let other = b.lease.as_ptr().addr();
      assert!(
        start + a.cap <= other || other + b.cap <= start,
        "two leases overlap"
      );
    }
    for Reader { of, .. } in readers {
      assert!(
        start + a.cap <= of.start || of.start + of.cap <= start,
        "a lease overlaps with a slot that is read"
      );
    }
  }
  for (index, reader) in readers.iter().enumerate() {
    assert!(
      reader.shared.data() == reader.of.data,
      "reader {index}: other bytes"
    );
  }
  if let Some(pool) = pool {
    for (index, &class) in classes.iter().take(CLASSES.len()).enumerate() {
      let stats = pool.stats(class).expect("the pool has this class");
      assert_eq!(
        (stats.free(), stats.fallbacks()),
        (model.free(index), model.fallbacks(index))
      );
    }
    assert_eq!(pool.oversize_fallbacks(), model.oversize());
  }
}

fuzz_target!(|bytes: &[u8]| {
  let [flags, heap, ops @ ..] = bytes else {
    return;
  };
  let zeroize = flags & 1 != 0;
  let fallback = match (flags >> 1) & 3 {
    0 => HeapFallback::Never,
    1 => HeapFallback::Oversize,
    _ => HeapFallback::OversizeAndExhausted,
  };
  let max_heap_len = MAX_HEAP_LENS[usize::from(heap & 7)];
  let specs = CLASSES.map(|(size, slots)| ClassSpec::new(size as u32, slots));
  let config = PoolConfig::new()
    .with_classes(&specs)
    .with_zeroize_on_return(zeroize)
    .with_heap_fallback(fallback)
    .with_max_heap_len(max_heap_len);
  let mut pool = Some(LocalSlabPool::new(config).expect("the classes build"));
  let names =
    LocalSlabPool::new(PoolConfig::new().with_classes(&NAMES)).expect("the four classes build");
  let classes: Vec<SizeClass> = names.classes().map(|(class, _)| class).collect();
  let mut model = PoolModel::new(&CLASSES, fallback, max_heap_len as usize);
  let mut live: Vec<Live> = Vec::new();
  let mut readers: Vec<Reader> = Vec::new();

  for op in ops.chunks_exact(3) {
    let opcode = op[0];
    let arg = usize::from(u16::from_le_bytes([op[1], op[2]]));
    let index = (!live.is_empty()).then(|| usize::from(opcode >> 4) % live.len());
    let reader = (arg % 2 == 1 && !readers.is_empty()).then(|| (arg >> 1) % readers.len());
    let acted = match (opcode & 15, index) {
      (0, _) => match &pool {
        Some(handle) if live.len() < MAX_LIVE => {
          let expected = model.checkout(arg);
          take(&mut live, handle.checkout(arg), expected)
        }
        _ => None,
      },
      (1, _) => match &pool {
        Some(handle) if live.len() < MAX_LIVE => {
          let class = arg % 4;
          if arg & 4 == 0 {
            let expected = model.checkout_class(class);
            take(&mut live, handle.checkout_class(classes[class]), expected)
          } else {
            let expected = model.checkout_slot(class);
            let got = handle.checkout_slot(classes[class]);
            assert_eq!(got.as_ref().map(observed), expected);
            live.extend(got.map(Live::new));
            None
          }
        }
        _ => None,
      },
      (2, Some(i)) => {
        let entry = &mut live[i];
        let (spare, bytes) = (entry.spare(), pattern(arg, opcode));
        match entry.lease.extend_from_slice(&bytes) {
          Ok(()) => {
            assert!(arg <= spare);
            entry.data.extend(bytes);
          }
          Err(LeaseError::NoSpace(payload)) => {
            assert!(arg > spare);
            assert_eq!((payload.requested(), payload.available()), (arg, spare));
          }
          Err(other) => panic!("extend: {other}"),
        }
        Some(i)
      }
      (3, Some(i)) => {
        let entry = &mut live[i];
        let n = arg.min(entry.spare());
        let bytes = pattern(n, opcode);
        entry.lease.spare_mut()[..n].write_copy_of_slice(&bytes);
        // SAFETY: the line above initialized the first `n` bytes of the spare.
        let committed = unsafe { entry.lease.commit(n) };
        assert_eq!(committed, Ok(()));
        entry.data.extend(bytes);
        Some(i)
      }
      (4, Some(i)) => {
        let entry = &mut live[i];
        let n = arg.min(entry.spare());
        let bytes = pattern(n, opcode);
        let filled = entry
          .lease
          .fill_with(|spare| Ok::<_, ()>(spare[..n].write_copy_of_slice(&bytes)));
        assert_eq!(filled, Ok(n));
        entry.data.extend(bytes);
        Some(i)
      }
      (5, Some(i)) => {
        let filled = live[i].lease.fill_with(|_| Ok::<&mut [u8], ()>(&mut []));
        assert_eq!(filled, Err(FillError::Detached));
        Some(i)
      }
      (6, Some(i)) => {
        let filled = live[i].lease.fill_with(|spare| {
          if let Some(first) = spare.first_mut() {
            first.write(0xEE);
          }
          Err::<&mut [u8], _>(())
        });
        assert_eq!(filled, Err(FillError::Inner(())));
        Some(i)
      }
      (7, Some(i)) => {
        let entry = &mut live[i];
        let len = entry.data.len();
        match entry.lease.consume(arg) {
          Ok(()) => {
            assert!(arg <= len);
            entry.data.drain(..arg);
            entry.head += arg;
            if entry.data.is_empty() {
              entry.head = 0;
            }
          }
          Err(LeaseError::Underflow(payload)) => {
            assert!(arg > len);
            assert_eq!((payload.requested(), payload.available()), (arg, len));
          }
          Err(other) => panic!("consume: {other}"),
        }
        Some(i)
      }
      (8, Some(i)) => {
        live[i].lease.compact();
        live[i].head = 0;
        Some(i)
      }
      (9, Some(i)) => {
        live[i].lease.clear();
        live[i].data.clear();
        live[i].head = 0;
        Some(i)
      }
      (10, Some(i)) => {
        relocate(&mut live, i, arg, &mut model);
        Some(i)
      }
      (11, Some(i)) if arg % 2 == 1 => {
        if readers.len() < MAX_LIVE {
          let entry = live.remove(i);
          let start = entry.lease.as_ptr().addr();
          match (entry.lease.into_shared(), entry.slot) {
            (Ok(shared), Some(slot)) => readers.push(Reader {
              shared,
              of: Rc::new(Shared {
                data: entry.data.into(),
                start,
                cap: entry.cap,
                slot,
              }),
            }),
            (Err(lease), None) => live.insert(i, Live { lease, ..entry }),
            (shared, slot) => panic!("shared: {}, slot: {slot:?}", shared.is_ok()),
          }
        }
        None
      }
      (11, Some(i)) => {
        let entry = live.remove(i);
        let data: Vec<u8> = entry.data.iter().copied().collect();
        match entry.lease.into_vec() {
          Ok(vec) => {
            assert!(entry.slot.is_none(), "a slab lease handed its buffer over");
            assert_eq!(vec, data);
            assert_eq!(vec.capacity(), entry.cap);
            None
          }
          Err(lease) => {
            assert!(
              entry.slot.is_some(),
              "a heap lease refused to hand its buffer over"
            );
            live.insert(i, Live { lease, ..entry });
            Some(i)
          }
        }
      }
      (12, _) if arg % 2 == 1 => {
        if let Some(reader) = reader
          && readers.len() < MAX_LIVE
        {
          readers.push(readers[reader].clone());
        }
        None
      }
      (12, Some(i)) => {
        let data: Vec<u8> = live[i].data.iter().copied().collect();
        assert_eq!(live[i].lease.to_vec().expect("the copy is allocated"), data);
        Some(i)
      }
      (13, _) if arg % 2 == 1 => {
        if let Some(reader) = reader {
          let Reader { shared, of } = readers.remove(reader);
          drop(shared);
          // The last one gives the slot back.
          model.give_back(Rc::into_inner(of).map(|of| of.slot));
        }
        None
      }
      (13, Some(i)) => {
        let entry = live.remove(i);
        let slot = entry.slot;
        drop(entry);
        model.give_back(slot);
        None
      }
      (14, Some(i)) => {
        let entry = &mut live[i];
        for byte in entry.lease.data_mut() {
          *byte = byte.wrapping_add(opcode);
        }
        for byte in &mut entry.data {
          *byte = byte.wrapping_add(opcode);
        }
        Some(i)
      }
      (15, _) if arg % 2 == 1 => {
        if let Some(handle) = &pool {
          let keep = ((arg >> 1) % 4) as u16;
          // The arenas are mapped on Linux, and elsewhere a trim does nothing.
          let expected = if cfg!(target_os = "linux") {
            model.trim(keep, handle.arena_align())
          } else {
            (0, 0)
          };
          let trimmed = handle.trim(keep);
          assert_eq!((trimmed.slots(), trimmed.bytes()), expected);
        }
        None
      }
      (15, _) => {
        pool = None;
        None
      }
      _ => None,
    };
    if let Some(i) = acted
      && let Some(entry) = live.get(i)
    {
      black_box(
        entry
          .lease
          .data()
          .iter()
          .fold(0_u8, |acc, &byte| acc ^ black_box(byte)),
      );
    }
    check(&live, &readers, &model, pool.as_ref(), &classes);
  }
});
