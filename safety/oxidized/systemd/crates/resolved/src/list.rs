//! What C links with pointers. All of these have interior mutability and never hand out a reference to their inside, so that they
//! can be fields of objects which are shared.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use indexmap::IndexMap;

/// A pointer to an object, or NULL.
pub struct Ptr<T>(RefCell<Option<Rc<T>>>);

impl<T> Default for Ptr<T> {
    fn default() -> Self {
        Self(RefCell::new(None))
    }
}

impl<T> From<Option<Rc<T>>> for Ptr<T> {
    fn from(object: Option<Rc<T>>) -> Self {
        Self(RefCell::new(object))
    }
}

impl<T> Ptr<T> {
    pub fn get(&self) -> Option<Rc<T>> {
        self.0.borrow().clone()
    }

    /// Returns what was there before.
    pub fn set(&self, object: Option<Rc<T>>) -> Option<Rc<T>> {
        self.0.replace(object)
    }

    pub fn take(&self) -> Option<Rc<T>> {
        self.0.take()
    }

    pub fn is_none(&self) -> bool {
        self.0.borrow().is_none()
    }

    pub fn is_some(&self) -> bool {
        self.0.borrow().is_some()
    }

    /// Whether it points to this very object.
    pub fn is(&self, object: &Rc<T>) -> bool {
        self.0
            .borrow()
            .as_ref()
            .is_some_and(|o| Rc::ptr_eq(o, object))
    }
}

/// Whether both are the same object, or both are NULL.
pub fn same<T>(a: Option<&Rc<T>>, b: Option<&Rc<T>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

/// `LIST_HEAD()`. Objects are compared by identity.
pub struct List<T>(RefCell<VecDeque<Rc<T>>>);

impl<T> Default for List<T> {
    fn default() -> Self {
        Self(RefCell::new(VecDeque::new()))
    }
}

impl<T> List<T> {
    fn position(&self, item: &Rc<T>) -> Option<usize> {
        self.0.borrow().iter().position(|i| Rc::ptr_eq(i, item))
    }

    pub fn prepend(&self, item: &Rc<T>) {
        self.0.borrow_mut().push_front(item.clone());
    }

    pub fn append(&self, item: &Rc<T>) {
        self.0.borrow_mut().push_back(item.clone());
    }

    /// Without `after` the item becomes the first one.
    pub fn insert_after(&self, after: Option<&Rc<T>>, item: &Rc<T>) {
        let i = after.and_then(|a| self.position(a)).map_or(0, |i| i + 1);
        self.0.borrow_mut().insert(i, item.clone());
    }

    /// Returns whether it was there.
    pub fn remove(&self, item: &Rc<T>) -> bool {
        let Some(i) = self.position(item) else {
            return false;
        };
        // The item is dropped only after the list is usable again.
        let item = self.0.borrow_mut().remove(i);
        item.is_some()
    }

    pub fn contains(&self, item: &Rc<T>) -> bool {
        self.position(item).is_some()
    }

    pub fn first(&self) -> Option<Rc<T>> {
        self.0.borrow().front().cloned()
    }

    /// `LIST_FIND_TAIL()`
    pub fn last(&self) -> Option<Rc<T>> {
        self.0.borrow().back().cloned()
    }

    /// `item->list_next`. An item that is not in the list has none.
    pub fn next(&self, item: &Rc<T>) -> Option<Rc<T>> {
        let i = self.position(item)?;
        self.0.borrow().get(i + 1).cloned()
    }

    /// `item->list_prev`
    pub fn previous(&self, item: &Rc<T>) -> Option<Rc<T>> {
        let i = self.position(item)?.checked_sub(1)?;
        self.0.borrow().get(i).cloned()
    }

    /// `f` must not change the list.
    pub fn find(&self, f: impl Fn(&Rc<T>) -> bool) -> Option<Rc<T>> {
        self.0.borrow().iter().find(|i| f(i)).cloned()
    }

    /// The items of this moment, for loops during which the list may change.
    pub fn to_vec(&self) -> Vec<Rc<T>> {
        self.0.borrow().iter().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.0.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }
}

/// A `Set` with `trivial_hash_ops`: objects are the same if they are at the same place.
pub struct PtrSet<T>(RefCell<IndexMap<*const T, Rc<T>>>);

impl<T> Default for PtrSet<T> {
    fn default() -> Self {
        Self(RefCell::new(IndexMap::new()))
    }
}

impl<T> PtrSet<T> {
    /// Returns whether it is new.
    pub fn insert(&self, item: &Rc<T>) -> bool {
        self.0
            .borrow_mut()
            .insert(Rc::as_ptr(item), item.clone())
            .is_none()
    }

    /// Returns whether it was there.
    pub fn remove(&self, item: &Rc<T>) -> bool {
        let item = self.0.borrow_mut().shift_remove(&Rc::as_ptr(item));
        item.is_some()
    }

    pub fn contains(&self, item: &Rc<T>) -> bool {
        self.0.borrow().contains_key(&Rc::as_ptr(item))
    }

    /// `set_first()`
    pub fn first(&self) -> Option<Rc<T>> {
        self.0.borrow().values().next().cloned()
    }

    /// `set_steal_first()`
    pub fn take_first(&self) -> Option<Rc<T>> {
        self.0.borrow_mut().shift_remove_index(0).map(|(_, i)| i)
    }

    /// `SWAP_TWO()`
    pub fn swap(&self, other: &Self) {
        self.0.swap(&other.0);
    }

    /// `set_move_one()`: moves the item to the other set. Returns false if it was not here.
    pub fn move_to(&self, other: &Self, item: &Rc<T>) -> bool {
        if !self.remove(item) {
            return false;
        }
        other.insert(item);
        true
    }

    pub fn to_vec(&self) -> Vec<Rc<T>> {
        self.0.borrow().values().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.0.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }

    pub fn clear(&self) {
        let items = self.0.take();
        drop(items);
    }
}

#[cfg(test)]
#[path = "tests/list.rs"]
mod tests;
