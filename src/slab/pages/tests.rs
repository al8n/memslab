use core::{cell::Cell, ops::Range};
use std::{vec, vec::Vec};

use super::{Run, Trimmed, checked_len, slots_within, sort_descending, split_run};

/// The pages a Linux host can have.
const PAGES: [usize; 3] = [4 << 10, 16 << 10, 64 << 10];

/// The unit in which the model counts: every slot and every page is a whole
/// number of these.
const BLOCK: usize = 4096;

/// The pages that may go back, from the definition: those of whose bytes every
/// one belongs to a chosen slot. It goes block by block, and rounds nothing.
fn model(chosen: &[bool], slot_size: usize, page: usize) -> Vec<usize> {
  let bytes = chosen.len() * slot_size;
  (0..bytes.div_ceil(page))
    .map(|index| index * page)
    .filter(|&start| {
      (start..start + page)
        .step_by(BLOCK)
        .all(|byte| chosen.get(byte / slot_size) == Some(&true))
    })
    .collect()
}

/// The start of every page in `ranges`.
fn starts(ranges: impl IntoIterator<Item = Range<usize>>, page: usize) -> Vec<usize> {
  let mut starts: Vec<usize> = ranges
    .into_iter()
    .flat_map(|range| range.step_by(page))
    .collect();
  starts.sort_unstable();
  starts
}

/// The pages that a trim of `ids` gives back, as `Arena::trim` finds them.
fn trimmed(ids: &[u16], slot_size: usize, page: usize) -> Vec<Range<usize>> {
  let cells: Vec<Cell<u16>> = ids.iter().copied().map(Cell::new).collect();
  sort_descending(&cells);
  let mut chosen = &cells[..];
  let mut ranges = Vec::new();
  while let Some((run, rest)) = split_run(chosen) {
    chosen = rest;
    ranges.extend(run.whole_pages(slot_size as u32, page));
  }
  ranges
}

/// Every run of every small arena, at every page, over slot sizes that take
/// every remainder a slot can have against a page.
#[test]
fn whole_pages_of_every_run_match_the_model() {
  let slots = if cfg!(miri) { 4_usize } else { 12 };
  let sizes: Vec<usize> = if cfg!(miri) {
    vec![1, 3, 5, 16, 17]
  } else {
    (1..=40).collect()
  };
  for page in PAGES {
    for blocks in &sizes {
      let slot_size = blocks * BLOCK;
      for first in 0..slots {
        for last in first..slots {
          let chosen: Vec<bool> = (0..slots).map(|id| (first..=last).contains(&id)).collect();
          let run = Run {
            first: first as u16,
            last: last as u16,
          };
          assert_eq!(
            starts(run.whole_pages(slot_size as u32, page), page),
            model(&chosen, slot_size, page),
            "slots {first} to {last} of {slot_size} bytes, page {page}"
          );
        }
      }
    }
  }
}

/// Every set of free slots of a small arena, sorted and split as a trim does.
#[test]
fn a_trim_of_every_subset_matches_the_model() {
  let slots = if cfg!(miri) { 4_u16 } else { 9 };
  let sizes: Vec<usize> = if cfg!(miri) {
    vec![1, 3, 17]
  } else {
    (1..=20).collect()
  };
  for page in PAGES {
    for blocks in &sizes {
      let slot_size = blocks * BLOCK;
      for set in 0..1_u32 << slots {
        let ids: Vec<u16> = (0..slots).filter(|id| (set >> id) & 1 == 1).collect();
        let chosen: Vec<bool> = (0..slots).map(|id| ids.contains(&id)).collect();
        assert_eq!(
          starts(trimmed(&ids, slot_size, page), page),
          model(&chosen, slot_size, page),
          "slots {ids:?} of {slot_size} bytes, page {page}"
        );
      }
    }
  }
}

/// Every slot size that a configuration can have: each multiple of 4 KiB that
/// a `u32` holds. The result is checked against what makes it right: whole
/// pages, inside the run, and with no other whole page beside them.
#[test]
fn whole_pages_at_every_slot_size() {
  let step = if cfg!(miri) { 52_361 } else { 1 };
  for blocks in (1..=u32::MAX / BLOCK as u32).step_by(step) {
    let slot_size = blocks * BLOCK as u32;
    for page in PAGES {
      for (first, last) in [(0, 0), (1, 1), (3, 5)] {
        // In `u64`, where nothing of this overflows, whatever `usize` is.
        let from = first * u64::from(slot_size);
        let to = (last + 1) * u64::from(slot_size);
        let run = Run {
          first: first as u16,
          last: last as u16,
        };
        let pages = run.whole_pages(slot_size, page);
        let page = page as u64;
        if to > usize::MAX as u64 {
          assert_eq!(pages, None);
          continue;
        }
        match pages {
          Some(pages) => {
            let (start, end) = (pages.start as u64, pages.end as u64);
            assert!(start < end && start.is_multiple_of(page) && end.is_multiple_of(page));
            assert!(from <= start && end <= to);
            assert!(start - from < page && to - end < page);
          }
          // No page fits: the first one that starts in the run ends past it.
          None => assert!(from.div_ceil(page) * page + page > to),
        }
      }
    }
  }
}

#[test]
fn whole_pages_refuses_a_page_that_is_no_power_of_two() {
  let run = Run { first: 0, last: 9 };
  for page in [0, 3 * 4096, 4097, usize::MAX] {
    assert_eq!(run.whole_pages(4096, page), None, "page {page}");
  }
  // The refusals were due to the page.
  assert_eq!(run.whole_pages(4096, 4096), Some(0..40_960));
}

#[test]
fn whole_pages_at_the_last_slot_there_can_be() {
  let run = Run {
    first: u16::MAX - 1,
    last: u16::MAX,
  };
  assert_eq!(
    run.whole_pages(4096, 4096),
    Some(65_534 * 4096..65_536 * 4096)
  );
}

#[test]
fn slots_within_counts_whole_slots() {
  // Slots of 12 KiB end at 12, 24, 36, 48, ... KiB.
  let kib = |from: usize, to: usize| from << 10..to << 10;
  for (pages, slots) in [
    (kib(0, 16), 1),
    (kib(0, 48), 4),
    (kib(16, 32), 0),
    (kib(16, 48), 2),
    (kib(4, 12), 0),
    (kib(0, 0), 0),
  ] {
    assert_eq!(slots_within(&pages, 12 << 10), Some(slots), "{pages:?}");
  }
  assert_eq!(slots_within(&kib(0, 16), 0), None);
}

#[test]
fn checked_len_takes_only_whole_pages_of_the_arena() {
  let len = 8 * 4096;
  assert_eq!(checked_len(&(0..len), len, 4096), Some(len));
  assert_eq!(checked_len(&(4096..12_288), len, 4096), Some(8192));
  assert_eq!(checked_len(&(4096..4096), len, 4096), Some(0));
  // The end inside a page: the system would round it up, into a neighbour.
  assert_eq!(checked_len(&(0..4097), len, 4096), None);
  assert_eq!(checked_len(&(0..8191), len, 4096), None);
  // The start inside a page.
  assert_eq!(checked_len(&(1..4096), len, 4096), None);
  // Whole pages of 4 KiB, but not of 16.
  assert_eq!(checked_len(&(0..4096), len, 16_384), None);
  // Past the arena.
  assert_eq!(checked_len(&(0..len + 4096), len, 4096), None);
  // Backwards.
  assert_eq!(
    checked_len(
      &Range {
        start: 8192,
        end: 4096
      },
      len,
      4096
    ),
    None
  );
}

/// `ids`, as `sort_descending` leaves them.
fn sorted(ids: &[u16]) -> Vec<u16> {
  let cells: Vec<Cell<u16>> = ids.iter().copied().map(Cell::new).collect();
  sort_descending(&cells);
  cells.iter().map(Cell::get).collect()
}

/// Checks every order of `ids`, by Heap's algorithm, and returns how many
/// there were.
fn check_orders(ids: &mut [u16], unplaced: usize) -> u32 {
  if unplaced <= 1 {
    let want: Vec<u16> = (0..ids.len() as u16).rev().collect();
    assert_eq!(sorted(ids), want, "from {ids:?}");
    return 1;
  }
  let mut orders = 0;
  for k in 0..unplaced {
    orders += check_orders(ids, unplaced - 1);
    let other = if unplaced.is_multiple_of(2) { k } else { 0 };
    ids.swap(other, unplaced - 1);
  }
  orders
}

#[test]
fn every_order_is_sorted_largest_first() {
  let longest = if cfg!(miri) { 4_u16 } else { 6 };
  for len in 0..=longest {
    let mut ids: Vec<u16> = (0..len).collect();
    let orders = check_orders(&mut ids, usize::from(len));
    assert_eq!(orders, (1..=u32::from(len)).product::<u32>());
  }
}

/// Longer lists, repeated ids among them, against std's sort: nothing is lost,
/// and nothing is repeated that was not.
#[test]
fn long_lists_are_sorted_as_std_sorts_them() {
  let mut state = 0x9E37_79B9_7F4A_7C15_u64;
  let mut next = || {
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    state
  };
  let longest = if cfg!(miri) { 300 } else { 32_768 };
  for len in [1, 2, 3, 31, 32, 33, 255, longest] {
    for modulo in [3, 100, 1 << 16] {
      let ids: Vec<u16> = (0..len).map(|_| (next() % modulo) as u16).collect();
      let mut want = ids.clone();
      want.sort_unstable();
      want.reverse();
      assert_eq!(sorted(&ids), want, "{len} ids below {modulo}");
    }
  }
}

/// `ids` split into runs, as `(first, last)`.
fn runs(ids: &[u16]) -> Vec<(u16, u16)> {
  let cells: Vec<Cell<u16>> = ids.iter().copied().map(Cell::new).collect();
  let mut rest = &cells[..];
  let mut runs = Vec::new();
  while let Some((run, after)) = split_run(rest) {
    runs.push((run.first, run.last));
    rest = after;
  }
  runs
}

#[test]
fn runs_are_the_ids_that_count_down_by_one() {
  assert!(runs(&[]).is_empty());
  assert_eq!(runs(&[7]), [(7, 7)]);
  assert_eq!(runs(&[9, 8, 7, 5, 3, 2]), [(7, 9), (5, 5), (2, 3)]);
  assert_eq!(runs(&[1, 0]), [(0, 1)]);
  assert_eq!(runs(&[u16::MAX, u16::MAX - 1]), [(u16::MAX - 1, u16::MAX)]);
}

/// Out of order, and with an id twice, the runs are shorter, and hold no id
/// that the list does not.
#[test]
fn runs_of_an_unsorted_list_hold_only_its_ids() {
  assert_eq!(runs(&[3, 4, 5]), [(3, 3), (4, 4), (5, 5)]);
  assert_eq!(runs(&[5, 5, 4]), [(5, 5), (4, 5)]);
  assert_eq!(runs(&[0, u16::MAX]), [(0, 0), (u16::MAX, u16::MAX)]);
}

#[test]
fn a_report_adds_up() {
  let mut report = Trimmed::default();
  assert_eq!((report.slots(), report.bytes()), (0, 0));
  report.add_pages(&(0..65_536), 20 << 10);
  assert_eq!((report.slots(), report.bytes()), (3, 65_536));
  report.merge(report);
  assert_eq!((report.slots(), report.bytes()), (6, 131_072));
  let mut most = Trimmed {
    slots: u32::MAX,
    bytes: usize::MAX,
  };
  most.merge(report);
  assert_eq!((most.slots(), most.bytes()), (u32::MAX, usize::MAX));
}
