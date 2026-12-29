//! `src/basic/prioq.c`, for event sources only. The order of equal entries is that of the heap, and programs can see it, so this has to be
//! the same algorithm.

use std::cmp::Ordering;

use super::sd_event_source;

/// An entry that is in no queue.
pub(super) const IDX_NULL: u32 = u32::MAX;

pub(super) type Compare = unsafe fn(*const sd_event_source, *const sd_event_source) -> Ordering;

struct Item {
    data: *mut sd_event_source,
    /// Where the source keeps its position in this queue.
    idx: *mut u32,
}

pub(super) struct Prioq {
    compare: Compare,
    items: Vec<Item>,
}

/// The sources in a queue have to exist until they are removed, which is what each function here relies on.
impl Prioq {
    pub(super) const fn new(compare: Compare) -> Self {
        Self {
            compare,
            items: Vec::new(),
        }
    }

    unsafe fn less(&self, a: usize, b: usize) -> bool {
        (self.compare)(self.items[a].data, self.items[b].data) == Ordering::Less
    }

    unsafe fn swap(&mut self, j: usize, k: usize) {
        self.items.swap(j, k);
        *self.items[j].idx = j as u32;
        *self.items[k].idx = k as u32;
    }

    unsafe fn shuffle_up(&mut self, mut idx: usize) -> usize {
        while idx > 0 {
            let k = (idx - 1) / 2;
            if !self.less(idx, k) {
                break;
            }
            self.swap(idx, k);
            idx = k;
        }
        idx
    }

    unsafe fn shuffle_down(&mut self, mut idx: usize) -> usize {
        loop {
            let right = (idx + 1) * 2;
            let left = right - 1;
            if left >= self.items.len() {
                break;
            }
            let mut smallest = if self.less(left, idx) { left } else { idx };
            if right < self.items.len() && self.less(right, smallest) {
                smallest = right;
            }
            if smallest == idx {
                break;
            }
            self.swap(idx, smallest);
            idx = smallest;
        }
        idx
    }

    pub(super) unsafe fn put(&mut self, data: *mut sd_event_source, idx: *mut u32) {
        let k = self.items.len();
        self.items.push(Item { data, idx });
        *idx = k as u32;
        self.shuffle_up(k);
    }

    unsafe fn find(&self, data: *mut sd_event_source, idx: *const u32) -> Option<usize> {
        let i = *idx as usize;
        self.items.get(i).filter(|item| item.data == data)?;
        Some(i)
    }

    /// Whether it was there.
    pub(super) unsafe fn remove(&mut self, data: *mut sd_event_source, idx: *const u32) -> bool {
        let Some(k) = self.find(data, idx) else {
            return false;
        };
        *self.items[k].idx = IDX_NULL;
        self.items.swap_remove(k);
        if let Some(moved) = self.items.get(k) {
            *moved.idx = k as u32;
            let k = self.shuffle_down(k);
            self.shuffle_up(k);
        }
        true
    }

    /// Has to be called whenever something changed that the order depends on.
    pub(super) unsafe fn reshuffle(&mut self, data: *mut sd_event_source, idx: *const u32) {
        if let Some(k) = self.find(data, idx) {
            let k = self.shuffle_down(k);
            self.shuffle_up(k);
        }
    }

    pub(super) fn peek(&self) -> Option<*mut sd_event_source> {
        self.items.first().map(|item| item.data)
    }
}
