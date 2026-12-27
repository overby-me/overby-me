//! Where the manager keeps its objects: they refer to each other by [`Id`], which goes stale with the object.

use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::ops::{Index, IndexMut};

use indexmap::{Equivalent, IndexMap};
use sd_basic::{Errno, Result};

pub struct Id<T> {
    index: u32,
    generation: u32,
    object: PhantomData<fn() -> T>,
}

impl<T> Clone for Id<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for Id<T> {}
impl<T> PartialEq for Id<T> {
    fn eq(&self, other: &Self) -> bool {
        (self.index, self.generation) == (other.index, other.generation)
    }
}
impl<T> Eq for Id<T> {}
impl<T> Hash for Id<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self.index, self.generation).hash(state);
    }
}
impl<T> fmt::Debug for Id<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}.{}", self.index, self.generation)
    }
}

pub trait Keyed {
    type Key: Clone + Hash + Eq;
    fn key(&self) -> &Self::Key;
}

struct Slot<T> {
    generation: u32,
    object: Option<T>,
}

pub struct Table<T: Keyed> {
    by_key: IndexMap<T::Key, Id<T>>,
    slots: Vec<Slot<T>>,
    free: Vec<u32>,
}

impl<T: Keyed> Default for Table<T> {
    fn default() -> Self {
        Self {
            by_key: IndexMap::new(),
            slots: Vec::new(),
            free: Vec::new(),
        }
    }
}

impl<T: Keyed> Table<T> {
    pub fn insert(&mut self, object: T) -> Result<Id<T>> {
        let key = object.key().clone();
        if self.by_key.contains_key(&key) {
            return Err(Errno::EEXIST);
        }
        let index = self.free.pop().unwrap_or_else(|| {
            self.slots.push(Slot {
                generation: 0,
                object: None,
            });
            self.slots.len() as u32 - 1
        });
        let slot = &mut self.slots[index as usize];
        slot.object = Some(object);
        let id = Id {
            index,
            generation: slot.generation,
            object: PhantomData,
        };
        self.by_key.insert(key, id);
        Ok(id)
    }

    pub fn remove(&mut self, id: Id<T>) -> Option<T> {
        let slot = self
            .slots
            .get_mut(id.index as usize)
            .filter(|s| s.generation == id.generation)?;
        let object = slot.object.take()?;
        slot.generation = slot.generation.wrapping_add(1);
        self.free.push(id.index);
        self.by_key.shift_remove(object.key());
        Some(object)
    }

    pub fn find<Q: ?Sized + Hash + Equivalent<T::Key>>(&self, key: &Q) -> Option<Id<T>> {
        self.by_key.get(key).copied()
    }

    pub fn get(&self, id: Id<T>) -> Option<&T> {
        self.slots
            .get(id.index as usize)
            .filter(|s| s.generation == id.generation)?
            .object
            .as_ref()
    }

    pub fn get_mut(&mut self, id: Id<T>) -> Option<&mut T> {
        self.slots
            .get_mut(id.index as usize)
            .filter(|s| s.generation == id.generation)?
            .object
            .as_mut()
    }

    /// A copy, so that objects can come and go while it is worked through. Those may be gone when it is their turn.
    pub fn ids(&self) -> Vec<Id<T>> {
        self.by_key.values().copied().collect()
    }

    pub fn first(&self) -> Option<Id<T>> {
        self.by_key.values().next().copied()
    }

    pub fn iter(&self) -> impl Iterator<Item = (Id<T>, &T)> {
        self.by_key.values().map(|id| (*id, &self[*id]))
    }

    pub fn len(&self) -> usize {
        self.by_key.len()
    }
}

impl<T: Keyed> Index<Id<T>> for Table<T> {
    type Output = T;
    #[expect(
        clippy::expect_used,
        reason = "as with any index, one that is not valid is a bug of the caller"
    )]
    fn index(&self, id: Id<T>) -> &T {
        self.get(id).expect("object is gone")
    }
}

impl<T: Keyed> IndexMut<Id<T>> for Table<T> {
    #[expect(
        clippy::expect_used,
        reason = "as with any index, one that is not valid is a bug of the caller"
    )]
    fn index_mut(&mut self, id: Id<T>) -> &mut T {
        self.get_mut(id).expect("object is gone")
    }
}
