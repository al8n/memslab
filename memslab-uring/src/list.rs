//! Lists that run through the places of a table, so that they need no memory of
//! their own, and any member can leave at once.

/// No place.
pub(crate) const NONE: u32 = u32::MAX;

/// What a place holds of one list: its neighbours, or [`NONE`] where there is
/// no neighbour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Link {
  before: u32,
  after: u32,
}

impl Link {
  /// The link of a place that is in no list.
  pub(crate) const NONE: Self = Self {
    before: NONE,
    after: NONE,
  };

  /// The place behind this one.
  #[inline]
  pub(crate) const fn after(&self) -> u32 {
    self.after
  }
}

/// A list of places of one table.
///
/// Its methods take the table's places, and the function that finds the list's
/// link in one of them. A caller passes the same two each time. It adds a place
/// that is in no list with that link, and removes one that is in this list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct List {
  first: u32,
  last: u32,
}

impl List {
  pub(crate) const EMPTY: Self = Self {
    first: NONE,
    last: NONE,
  };

  /// The first member, if there is one.
  #[inline]
  pub(crate) const fn first(&self) -> Option<u32> {
    if self.first == NONE {
      None
    } else {
      Some(self.first)
    }
  }

  #[inline]
  pub(crate) const fn is_empty(&self) -> bool {
    self.first == NONE
  }

  /// Adds the place `index` behind the others.
  #[inline]
  pub(crate) fn push<T>(
    &mut self,
    places: &mut [T],
    index: u32,
    link: impl Fn(&mut T) -> &mut Link,
  ) {
    let Some(place) = places.get_mut(index as usize) else {
      return;
    };
    *link(place) = Link {
      before: self.last,
      after: NONE,
    };
    match places.get_mut(self.last as usize) {
      Some(last) => link(last).after = index,
      None => self.first = index,
    }
    self.last = index;
  }

  /// Adds the place `index` in front of the others.
  #[inline]
  pub(crate) fn push_first<T>(
    &mut self,
    places: &mut [T],
    index: u32,
    link: impl Fn(&mut T) -> &mut Link,
  ) {
    let Some(place) = places.get_mut(index as usize) else {
      return;
    };
    *link(place) = Link {
      before: NONE,
      after: self.first,
    };
    match places.get_mut(self.first as usize) {
      Some(first) => link(first).before = index,
      None => self.last = index,
    }
    self.first = index;
  }

  /// Takes the place `index` out, wherever it stands.
  #[inline]
  pub(crate) fn remove<T>(
    &mut self,
    places: &mut [T],
    index: u32,
    link: impl Fn(&mut T) -> &mut Link,
  ) {
    let Some(place) = places.get_mut(index as usize) else {
      return;
    };
    let Link { before, after } = core::mem::replace(link(place), Link::NONE);
    match places.get_mut(before as usize) {
      Some(place) => link(place).after = after,
      None => self.first = after,
    }
    match places.get_mut(after as usize) {
      Some(place) => link(place).before = before,
      None => self.last = before,
    }
  }
}

#[cfg(test)]
mod tests;
