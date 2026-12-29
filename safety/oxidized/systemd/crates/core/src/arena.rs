//! Storage for the objects upstream links with pointers. A handle to an object
//! that is gone finds nothing, even after its slot was used again.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;

pub struct Idx<T> {
    index: u32,
    generation: u32,
    marker: PhantomData<fn() -> T>,
}

impl<T> Clone for Idx<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Idx<T> {}

impl<T> PartialEq for Idx<T> {
    fn eq(&self, other: &Self) -> bool {
        (self.index, self.generation) == (other.index, other.generation)
    }
}

impl<T> Eq for Idx<T> {}

impl<T> Hash for Idx<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.index.hash(state);
        self.generation.hash(state);
    }
}

impl<T> fmt::Debug for Idx<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}.{}", self.index, self.generation)
    }
}

struct Slot<T> {
    generation: u32,
    value: Option<Box<T>>,
}

pub struct Arena<T> {
    slots: Vec<Slot<T>>,
    free: Vec<usize>,
}

impl<T> Default for Arena<T> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
        }
    }
}

impl<T> Arena<T> {
    pub fn insert(&mut self, value: T) -> Idx<T> {
        let index = self.free.pop().unwrap_or_else(|| {
            self.slots.push(Slot {
                generation: 0,
                value: None,
            });
            self.slots.len() - 1
        });
        let slot = &mut self.slots[index];
        slot.value = Some(Box::new(value));
        Idx {
            // The memory ends before the numbers do.
            index: index as u32,
            generation: slot.generation,
            marker: PhantomData,
        }
    }

    pub fn remove(&mut self, idx: Idx<T>) -> Option<Box<T>> {
        let slot = self
            .slots
            .get_mut(idx.index as usize)
            .filter(|s| s.generation == idx.generation)?;
        let value = slot.value.take()?;
        slot.generation = slot.generation.wrapping_add(1);
        self.free.push(idx.index as usize);
        Some(value)
    }

    pub fn get(&self, idx: Idx<T>) -> Option<&T> {
        self.slots
            .get(idx.index as usize)
            .filter(|s| s.generation == idx.generation)?
            .value
            .as_deref()
    }

    pub fn get_mut(&mut self, idx: Idx<T>) -> Option<&mut T> {
        self.slots
            .get_mut(idx.index as usize)
            .filter(|s| s.generation == idx.generation)?
            .value
            .as_deref_mut()
    }

    pub fn contains(&self, idx: Idx<T>) -> bool {
        self.get(idx).is_some()
    }

    pub fn iter(&self) -> impl Iterator<Item = (Idx<T>, &T)> {
        self.slots.iter().enumerate().filter_map(|(index, slot)| {
            let value = slot.value.as_deref()?;
            Some((
                Idx {
                    index: index as u32,
                    generation: slot.generation,
                    marker: PhantomData,
                },
                value,
            ))
        })
    }

    pub fn len(&self) -> usize {
        self.slots.len() - self.free.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stale_handle_finds_nothing() {
        let mut arena = Arena::default();
        let a = arena.insert("a");
        assert_eq!(arena.remove(a).as_deref(), Some(&"a"));
        let b = arena.insert("b");
        assert_ne!(a, b);
        assert_eq!((arena.get(a), arena.get(b)), (None, Some(&"b")));
        assert_eq!((arena.remove(a), arena.len()), (None, 1));
    }
}
