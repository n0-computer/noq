//! A sorted map for packet numbers that are inserted in increasing order.

use alloc::collections::{BTreeMap, btree_map};
use core::{mem, ops::Range};

use run::Run;

mod run;
#[cfg(test)]
mod tests;

/// A sorted map from packet number to `T`.
///
/// Packet numbers are inserted in increasing order, possibly with gaps, and removed in any
/// order. Memory stays proportional to the number of entries, whatever the gaps between them,
/// because the map is used for packet numbers whose removal a peer controls.
///
/// # Representation
///
/// Values are stored in runs of consecutive packet numbers. Inserting after a gap starts a new
/// run, removing a value from the middle of a run splits it in two, and a run is freed once
/// empty. Runs never merge, because inserts only append.
///
/// The last run, the one with the highest packet numbers, is kept outside the tree. It is the
/// only run that grows, and on a connection without loss it holds every entry, so the common
/// operations do not touch the tree at all. Without loss the map behaves like one `VecDeque`.
///
/// The tree key of every other run is a lower bound for its first packet number, not that
/// number itself: removing the first value of a run only advances [`Span::start`] and leaves
/// the tree alone. The keys stay ordered because runs in the tree never grow.
///
/// # Costs
///
/// - Insert: amortized O(1) to append to the last run, plus O(log runs) to move the last run into
///   the tree after a gap.
/// - Get and remove: O(1) in the last run, O(log runs) in the tree. Removing from either end of a
///   run moves no values. Removing from the middle moves the smaller side into a new run. A value
///   only moves when it is on the smaller side, so it moves at most about 2 * log2(n) times in its
///   lifetime.
/// - Memory: less than 2 slots per value in every run but the last, which may hold up to 4 slots
///   per value, or 16 slots if that is more.
#[derive(Debug)]
pub(super) struct PacketMap<T> {
    /// Every run but the last, keyed by a lower bound of their first packet number.
    runs: BTreeMap<u64, Span<T>>,
    /// The run with the highest packet numbers, or `None` if the map is empty.
    last: Option<Span<T>>,
    /// An upper bound for the packet numbers in `runs`.
    ///
    /// Updated whenever a run moves into the tree, but not when entries leave it, so it may
    /// be stale but is never too low. Lets range queries above the tree skip it.
    tree_end: u64,
}

impl<T> Default for PacketMap<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> PacketMap<T> {
    pub(super) fn new() -> Self {
        Self {
            runs: BTreeMap::new(),
            last: None,
            tree_end: 0,
        }
    }

    /// Inserts `value` at `pn`.
    ///
    /// The caller must supply packet numbers in strictly increasing order, including across
    /// removals. The map relies on that order: only the last run ever grows, which keeps the
    /// tree keys valid.
    ///
    /// Fails, leaving the map unchanged, if `pn` is not larger than the largest packet number
    /// currently retained. Removed packet numbers are not remembered, so this check does not
    /// fully enforce the caller's ordering requirement.
    pub(super) fn insert(&mut self, pn: u64, value: T) -> Result<(), ()> {
        let Some(last) = &mut self.last else {
            self.last = Some(Span::new(pn, value));
            return Ok(());
        };
        let end = last.last();
        if pn <= end {
            return Err(());
        }
        if pn == end + 1 {
            last.values.push_back(value);
        } else {
            // A skipped packet number: the current last run will not grow any more.
            let mut previous = mem::replace(last, Span::new(pn, value));
            previous.values.shrink(false);
            self.tree_end = previous.last();
            self.runs.insert(previous.start, previous);
        }
        Ok(())
    }

    pub(super) fn get(&self, pn: u64) -> Option<&T> {
        let last = self.last.as_ref()?;
        let span = if pn >= last.start {
            last
        } else {
            self.runs.range(..=pn).next_back()?.1
        };
        span.values.get(span.index(pn)?)
    }

    pub(super) fn remove(&mut self, pn: u64) -> Option<T> {
        let last = self.last.as_mut()?;
        if pn >= last.start {
            let index = last.index(pn)?;
            Some(self.remove_from_last(pn, index))
        } else {
            self.remove_from_tree(pn)
        }
    }

    /// Removes the value at `index` of the last run, which holds `pn`.
    fn remove_from_last(&mut self, pn: u64, index: usize) -> T {
        let last = self.last.as_mut().expect("caller found the last run");
        let len = last.values.len();
        if len == 1 {
            // The last run in the tree becomes the last run. It is already shrunk.
            let span = mem::replace(&mut self.last, self.runs.pop_last().map(|(_, span)| span));
            let span = span.expect("caller found the last run");
            return span
                .values
                .into_iter()
                .next()
                .expect("runs are never empty");
        }
        let value = if index == 0 {
            last.start += 1;
            last.values.pop_front()
        } else if index == len - 1 {
            last.values.pop_back()
        } else {
            let mut back = last.values.split_off(index);
            let value = back.pop_front();
            back.shrink(true);
            // The front half moves into the tree, the back half stays the last run.
            let mut front = mem::replace(
                last,
                Span {
                    start: pn + 1,
                    values: back,
                },
            );
            front.values.shrink(false);
            self.tree_end = front.last();
            self.runs.insert(front.start, front);
            return value.expect("both halves are non-empty");
        };
        last.values.shrink(true);
        value.expect("the run holds more than one value")
    }

    /// Removes `pn` from the runs in the tree.
    fn remove_from_tree(&mut self, pn: u64) -> Option<T> {
        let (&key, span) = self.runs.range_mut(..=pn).next_back()?;
        let index = span.index(pn)?;
        let len = span.values.len();
        if len == 1 {
            let span = self.runs.remove(&key).expect("key was just found");
            return span.values.into_iter().next();
        }
        let value = if index == 0 {
            span.start += 1;
            span.values.pop_front()
        } else if index == len - 1 {
            span.values.pop_back()
        } else {
            let mut back = span.values.split_off(index);
            let value = back.pop_front();
            span.values.shrink(false);
            back.shrink(false);
            self.runs.insert(
                pn + 1,
                Span {
                    start: pn + 1,
                    values: back,
                },
            );
            return value;
        };
        span.values.shrink(false);
        value
    }

    /// Iterates over the entries with packet numbers in `range`, in ascending order.
    pub(super) fn iter_range(&self, range: Range<u64>) -> impl Iterator<Item = (u64, &T)> + '_ {
        let Range { start, end } = range;
        // Skip the tree if it holds nothing at or above `start`.
        let tree = if !self.runs.is_empty() && start <= self.tree_end {
            // The run holding `start` may be keyed below it.
            let first = self
                .runs
                .range(..=start)
                .next_back()
                .map_or(start, |(&key, _)| key);
            self.runs.range(first..end.max(first))
        } else {
            // An empty range, without a search.
            btree_map::Range::default()
        };
        tree.map(|(_, span)| span)
            .chain(self.last.iter())
            .flat_map(move |span| span.entries_in(start, end))
    }

    /// Iterates over all entries in ascending order.
    pub(super) fn iter(&self) -> impl Iterator<Item = (u64, &T)> + '_ {
        self.runs
            .values()
            .chain(self.last.iter())
            .flat_map(Span::entries)
    }

    /// Iterates over all values in ascending order of their packet numbers.
    pub(super) fn values(&self) -> impl Iterator<Item = &T> + '_ {
        self.runs
            .values()
            .chain(self.last.iter())
            .flat_map(|span| span.values.iter())
    }

    /// Iterates over all values in ascending order of their packet numbers.
    pub(super) fn values_mut(&mut self) -> impl Iterator<Item = &mut T> + '_ {
        self.runs
            .values_mut()
            .chain(self.last.iter_mut())
            .flat_map(|span| span.values.iter_mut())
    }

    /// Turns the map into an iterator over all entries in ascending order of their packet numbers.
    pub(super) fn into_iter(self) -> impl Iterator<Item = (u64, T)> {
        self.runs
            .into_values()
            .chain(self.last)
            .flat_map(|span| (span.start..).zip(span.values))
    }
}

/// A run and the packet number of its first value.
#[derive(Debug)]
struct Span<T> {
    start: u64,
    values: Run<T>,
}

impl<T> Span<T> {
    fn new(pn: u64, value: T) -> Self {
        Self {
            start: pn,
            values: Run::One(value),
        }
    }

    /// The packet number of the last value.
    fn last(&self) -> u64 {
        self.start + (self.values.len() - 1) as u64
    }

    /// The index of `pn` in this run, if the run holds it.
    fn index(&self, pn: u64) -> Option<usize> {
        let index = usize::try_from(pn.checked_sub(self.start)?).ok()?;
        (index < self.values.len()).then_some(index)
    }

    /// Iterates over the entries of this run in ascending order.
    fn entries(&self) -> impl Iterator<Item = (u64, &T)> + '_ {
        let start = self.start;
        self.values
            .iter()
            .enumerate()
            .map(move |(index, value)| (start + index as u64, value))
    }

    /// Iterates over the entries of this run with packet numbers in `start..end`.
    fn entries_in(&self, start: u64, end: u64) -> impl Iterator<Item = (u64, &T)> + '_ {
        // The index of `pn` in the run, or 0 if `pn` is below the run.
        let index = |pn: u64| usize::try_from(pn.saturating_sub(self.start)).unwrap_or(usize::MAX);
        let first_pn = self.start;
        // Skipping on the enumerated slices jumps there directly instead of visiting each value.
        self.values
            .iter()
            .enumerate()
            .take(index(end))
            .skip(index(start))
            .map(move |(offset, value)| (first_pn + offset as u64, value))
    }
}
