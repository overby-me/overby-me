use std::cell::Cell;

use super::*;

fn items(n: i32) -> Vec<Rc<i32>> {
    (0..n).map(Rc::new).collect()
}

fn values(l: &List<i32>) -> Vec<i32> {
    l.to_vec().iter().map(|i| **i).collect()
}

#[test]
fn list_order() {
    let i = items(5);
    let l = List::default();
    assert!(l.is_empty() && l.first().is_none() && l.last().is_none());

    l.prepend(&i[0]);
    l.prepend(&i[1]);
    l.append(&i[2]);
    l.insert_after(Some(&i[1]), &i[3]);
    l.insert_after(None, &i[4]);
    assert_eq!(values(&l), [4, 1, 3, 0, 2]);
    assert_eq!(l.len(), 5);
    assert_eq!((l.first(), l.last()), (Some(Rc::new(4)), Some(Rc::new(2))));
    assert_eq!((l.next(&i[1]), l.next(&i[2])), (Some(i[3].clone()), None));
    assert_eq!(
        (l.previous(&i[3]), l.previous(&i[4])),
        (Some(i[1].clone()), None)
    );
    assert_eq!(l.find(|i| **i < 3), Some(i[1].clone()));

    assert!(l.remove(&i[3]));
    assert!(!l.remove(&i[3]));
    assert_eq!(values(&l), [4, 1, 0, 2]);
}

#[test]
fn items_are_compared_by_identity() {
    let (a, b) = (Rc::new(1), Rc::new(1));
    let l = List::default();
    l.append(&a);
    assert!(l.contains(&a) && !l.contains(&b) && !l.remove(&b));
    assert!(l.next(&b).is_none() && l.previous(&b).is_none());

    let s = PtrSet::default();
    assert!(s.insert(&a) && !s.insert(&a) && s.insert(&b));
    assert_eq!(s.len(), 2);
    assert!(s.remove(&a) && !s.remove(&a) && s.contains(&b));

    assert!(same(Some(&a), Some(&a)) && !same(Some(&a), Some(&b)));
    assert!(same::<i32>(None, None) && !same(None, Some(&a)));
}

#[test]
fn set_operations() {
    let i = items(3);
    let (s, done) = (PtrSet::default(), PtrSet::default());
    for i in &i {
        s.insert(i);
    }
    assert!(s.move_to(&done, &i[1]) && !s.move_to(&done, &i[1]));
    assert!(done.contains(&i[1]) && !s.contains(&i[1]));
    assert_eq!(s.first().as_deref(), Some(&0));
    assert_eq!(s.take_first().as_deref(), Some(&0));
    assert_eq!(s.to_vec(), [i[2].clone()]);
    s.clear();
    assert!(s.is_empty() && s.take_first().is_none());
}

#[test]
fn pointer() {
    let (a, b) = (Rc::new(1), Rc::new(1));
    let p = Ptr::default();
    assert!(p.is_none() && !p.is(&a));
    assert!(p.set(Some(a.clone())).is_none());
    assert!(p.is_some() && p.is(&a) && !p.is(&b));
    assert!(p.set(Some(b.clone())).is_some_and(|o| Rc::ptr_eq(&o, &a)));
    assert!(p.take().is_some() && p.get().is_none());
}

/// Whoever is dropped when it is taken out may look at the list.
#[test]
fn drop_may_use_the_list() {
    struct Item(Rc<List<Item>>, Rc<Cell<usize>>);
    impl Drop for Item {
        fn drop(&mut self) {
            self.1.set(self.0.len() + 1);
        }
    }
    let (l, seen) = (Rc::new(List::default()), Rc::new(Cell::new(0)));
    let item = Rc::new(Item(l.clone(), seen.clone()));
    l.append(&item);
    let raw = Rc::downgrade(&item);
    let only = raw.upgrade().expect("still there");
    drop(item);
    assert!(l.remove(&only));
    drop(only);
    assert_eq!(seen.get(), 1);
}
