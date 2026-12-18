//! `PoolConfig::resolve`'s reference model. It follows the resolution order of
//! the order of `resolve` itself literally, in `u128` arithmetic. Plain Rust, with
//! no proptest, so `fuzz/` includes it too.
#![allow(dead_code)]

/// A refusal: the `BuildError` variant's name, and its payload numbers. A
/// `ClassFault` is `(position, slot size, slots)`; `TooManyClasses` and
/// `SlotAlign` carry their one number first; `NoClasses` carries none.
pub type Refusal = (&'static str, usize, u64, u32);

/// The default classes, as `(at_least, size, slots)`.
const DEFAULT: [(bool, u32, u16); 4] = [
  (true, 4 << 10, 256),
  (true, 16 << 10, 256),
  (true, 64 << 10, 64),
  (true, 256 << 10, 16),
];

const MAX_CLASSES: usize = 8;
const MAX_SLOTS: u128 = 32_768;
const MIN_SLOT_ALIGN: usize = 4096;

/// What `resolve` must give: the exact classes, as `(slot size, slots)`, or
/// the refusal. `classes` is an explicit list, or `None` for the default set;
/// `given` is how many classes the list had. `page` is the host's page size.
pub fn expect_resolve(
  classes: Option<&[(bool, u32, u16)]>,
  given: usize,
  slot_align: usize,
  page: usize,
) -> Result<Vec<(u32, u16)>, Refusal> {
  if slot_align < MIN_SLOT_ALIGN || !slot_align.is_power_of_two() {
    return Err(("SlotAlign", slot_align, 0, 0));
  }
  let align = slot_align as u128;
  // A page size that is not a power of two is ignored.
  let arena_align = if page.is_power_of_two() {
    page.max(slot_align)
  } else {
    slot_align
  } as u128;
  let explicit = classes.is_some();
  let list: Vec<(bool, u32, u16)> = match classes {
    Some(list) => {
      if given > MAX_CLASSES {
        return Err(("TooManyClasses", given, 0, 0));
      }
      if given == 0 {
        return Err(("NoClasses", 0, 0, 0));
      }
      list[..given].to_vec()
    }
    None => DEFAULT.to_vec(),
  };

  // The classes so far, as `(slot size, slots)`.
  let mut resolved: Vec<(u128, u128)> = Vec::new();
  for (position, &(at_least, size, slots)) in list.iter().enumerate() {
    let fault = |name| Err((name, position, u64::from(size), u32::from(slots)));
    let slot_size = if at_least {
      let rounded = u128::from(size).div_ceil(align) * align;
      let rounded = rounded.max(align);
      if rounded > u128::from(u32::MAX) {
        return fault("SlotSize");
      }
      rounded
    } else {
      if size == 0 {
        return fault("SlotSize");
      }
      if u128::from(size) % align != 0 {
        return fault("SlotNotAligned");
      }
      u128::from(size)
    };
    if slots == 0 || u128::from(slots) > MAX_SLOTS {
      return Err(("SlotCount", position, slot_size as u64, u32::from(slots)));
    }
    if let Some(previous) = resolved.last_mut() {
      if slot_size < previous.0 || (slot_size == previous.0 && explicit) {
        return Err(("ClassOrder", position, slot_size as u64, u32::from(slots)));
      }
      if slot_size == previous.0 {
        // The default set only: two classes rounded to one size merge, and
        // their slot counts add, saturating at `u16::MAX`.
        let merged = (previous.1 + u128::from(slots)).min(u128::from(u16::MAX));
        if merged > MAX_SLOTS {
          return Err(("SlotCount", position, slot_size as u64, merged as u32));
        }
        previous.1 = merged;
        continue;
      }
    }
    resolved.push((slot_size, u128::from(slots)));
  }

  for (position, &(slot_size, slots)) in resolved.iter().enumerate() {
    let bytes = slot_size * slots;
    let rounded = bytes.div_ceil(arena_align) * arena_align;
    // `usize` arithmetic, then a `Layout`: at most `isize::MAX` bytes.
    if bytes > usize::MAX as u128 || rounded > isize::MAX as u128 {
      return Err(("ArenaTooLarge", position, slot_size as u64, slots as u32));
    }
  }
  Ok(
    resolved
      .into_iter()
      .map(|(slot_size, slots)| (slot_size as u32, slots as u16))
      .collect(),
  )
}
