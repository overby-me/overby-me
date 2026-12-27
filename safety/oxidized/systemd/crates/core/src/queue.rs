//! The queues of the manager, upstream's `LIST_HEAD(Unit, ..._queue)`.

use std::hash::Hash;

use indexmap::IndexSet;

/// Most of upstream's queues are stacks: what was prepended last comes out
/// first. An entry is in a queue at most once.
pub struct Queue<T>(IndexSet<T>);

impl<T: Copy + Eq + Hash> Default for Queue<T> {
    fn default() -> Self {
        Self(IndexSet::new())
    }
}

impl<T: Copy + Eq + Hash> Queue<T> {
    /// `LIST_PREPEND()`. Returns false if the entry is queued already.
    pub fn prepend(&mut self, x: T) -> bool {
        self.0.insert(x)
    }

    /// `LIST_APPEND()`
    pub fn append(&mut self, x: T) -> bool {
        !self.0.contains(&x) && self.0.shift_insert(0, x)
    }

    /// Removes and returns the head.
    pub fn pop(&mut self) -> Option<T> {
        self.0.pop()
    }

    pub fn head(&self) -> Option<T> {
        self.0.last().copied()
    }

    pub fn remove(&mut self, x: T) -> bool {
        self.0.shift_remove(&x)
    }

    pub fn contains(&self, x: T) -> bool {
        self.0.contains(&x)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// From the head on.
    pub fn iter(&self) -> impl Iterator<Item = T> + '_ {
        self.0.iter().rev().copied()
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepended_entries_come_out_first() {
        let mut q = Queue::default();
        assert!(q.prepend(1) && q.prepend(2) && !q.prepend(1) && q.append(3));
        assert_eq!(q.iter().collect::<Vec<_>>(), [2, 1, 3]);
        assert!(q.remove(1));
        assert_eq!((q.pop(), q.pop(), q.pop()), (Some(2), Some(3), None));
    }
}
