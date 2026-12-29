//! The dependencies of a unit. `BTreeMap` and `IndexMap` would do, but take 2 KB for each unit, most of it unused.

use indexmap::IndexMap;
use sd_basic::unit_def::UnitDependency;

use super::{UnitDependencyInfo, UnitIdx};

/// From how many entries on an index is worth its memory. Few units have so many, targets and slices for example.
const MANY: usize = 32;

/// The units at the other end of one type of dependency, in the order in which they were added.
#[derive(Clone, Debug)]
pub struct Dependencies(List);

#[derive(Clone, Debug)]
enum List {
    Few(Vec<(UnitIdx, UnitDependencyInfo)>),
    Many(Box<IndexMap<UnitIdx, UnitDependencyInfo>>),
}

impl Default for Dependencies {
    fn default() -> Self {
        Self(List::Few(Vec::new()))
    }
}

impl Dependencies {
    pub fn iter(&self) -> impl Iterator<Item = (UnitIdx, &UnitDependencyInfo)> {
        let (few, many) = match &self.0 {
            List::Few(l) => (Some(l), None),
            List::Many(l) => (None, Some(l)),
        };
        let few = few.into_iter().flatten().map(|(u, info)| (*u, info));
        few.chain(
            many.into_iter()
                .flat_map(|l| l.iter())
                .map(|(u, info)| (*u, info)),
        )
    }

    pub fn keys(&self) -> impl Iterator<Item = UnitIdx> {
        self.iter().map(|(u, _)| u)
    }

    pub fn is_empty(&self) -> bool {
        self.keys().next().is_none()
    }

    pub fn get(&self, u: UnitIdx) -> Option<&UnitDependencyInfo> {
        match &self.0 {
            List::Few(l) => l
                .iter()
                .find(|(other, _)| *other == u)
                .map(|(_, info)| info),
            List::Many(l) => l.get(&u),
        }
    }

    pub fn get_mut(&mut self, u: UnitIdx) -> Option<&mut UnitDependencyInfo> {
        match &mut self.0 {
            List::Few(l) => l
                .iter_mut()
                .find(|(other, _)| *other == u)
                .map(|(_, info)| info),
            List::Many(l) => l.get_mut(&u),
        }
    }

    pub fn contains(&self, u: UnitIdx) -> bool {
        self.get(u).is_some()
    }

    pub fn get_or_insert(&mut self, u: UnitIdx) -> &mut UnitDependencyInfo {
        if let List::Few(l) = &mut self.0
            && l.len() >= MANY
        {
            self.0 = List::Many(Box::new(std::mem::take(l).into_iter().collect()));
        }
        match &mut self.0 {
            List::Few(l) => {
                let i = l
                    .iter()
                    .position(|(other, _)| *other == u)
                    .unwrap_or(l.len());
                if i == l.len() {
                    l.push((u, UnitDependencyInfo::default()));
                }
                &mut l[i].1
            }
            List::Many(l) => l.entry(u).or_default(),
        }
    }

    /// Keeps the order of the others.
    pub fn remove(&mut self, u: UnitIdx) -> Option<UnitDependencyInfo> {
        match &mut self.0 {
            List::Few(l) => {
                let i = l.iter().position(|(other, _)| *other == u)?;
                Some(l.remove(i).1)
            }
            List::Many(l) => l.shift_remove(&u),
        }
    }
}

/// Sorted by type, in the order of [`UnitDependency`].
#[derive(Clone, Debug, Default)]
pub struct DependencyTable(Vec<(UnitDependency, Dependencies)>);

impl DependencyTable {
    fn find(&self, d: UnitDependency) -> Result<usize, usize> {
        self.0.binary_search_by_key(&d, |(d, _)| *d)
    }

    pub fn iter(&self) -> impl Iterator<Item = (UnitDependency, &Dependencies)> {
        self.0.iter().map(|(d, l)| (*d, l))
    }

    pub fn keys(&self) -> impl Iterator<Item = UnitDependency> {
        self.iter().map(|(d, _)| d)
    }

    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut Dependencies> {
        self.0.iter_mut().map(|(_, l)| l)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, d: UnitDependency) -> Option<&Dependencies> {
        self.find(d).ok().map(|i| &self.0[i].1)
    }

    pub fn get_mut(&mut self, d: UnitDependency) -> Option<&mut Dependencies> {
        self.find(d).ok().map(|i| &mut self.0[i].1)
    }

    pub fn get_or_insert(&mut self, d: UnitDependency) -> &mut Dependencies {
        let i = self.find(d).unwrap_or_else(|i| {
            self.0.insert(i, (d, Dependencies::default()));
            i
        });
        &mut self.0[i].1
    }

    pub fn remove(&mut self, d: UnitDependency) -> Option<Dependencies> {
        self.find(d).ok().map(|i| self.0.remove(i).1)
    }

    pub fn pop_first(&mut self) -> Option<(UnitDependency, Dependencies)> {
        (!self.0.is_empty()).then(|| self.0.remove(0))
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::test_manager;
    use crate::unit::{UnitDependencyMask, unit_new_for_name};

    fn units(n: usize) -> Vec<UnitIdx> {
        let m = &mut test_manager();
        (0..n)
            .map(|i| unit_new_for_name(m, &format!("t{i}.target")).unwrap())
            .collect()
    }

    #[test]
    fn short_and_long_lists_are_the_same() {
        let units = units(3 * MANY);
        let mut list = Dependencies::default();
        for (n, u) in units.iter().enumerate() {
            assert!(!list.contains(*u) && list.get_mut(*u).is_none());
            list.get_or_insert(*u).origin_mask |= UnitDependencyMask::FILE;
            list.get_or_insert(*u).destination_mask |= UnitDependencyMask::UDEV;
            assert_eq!(list.iter().count(), n + 1);
            assert!(list.keys().eq(units[..=n].iter().copied()));
        }
        let info = UnitDependencyInfo {
            origin_mask: UnitDependencyMask::FILE,
            destination_mask: UnitDependencyMask::UDEV,
        };
        assert!(list.iter().all(|(_, i)| *i == info));
        for (n, u) in units.iter().enumerate() {
            assert_eq!((list.remove(*u), list.remove(*u)), (Some(info), None));
            assert!(list.keys().eq(units[n + 1..].iter().copied()));
        }
        assert!(list.is_empty());
    }

    #[test]
    fn types_are_sorted() {
        use UnitDependency as D;
        let u = units(1)[0];
        let mut table = DependencyTable::default();
        for d in [D::After, D::Wants, D::Requires, D::Wants, D::InSlice] {
            table.get_or_insert(d).get_or_insert(u);
        }
        let mut sorted = [D::After, D::Wants, D::Requires, D::InSlice];
        sorted.sort();
        assert!(table.keys().eq(sorted));
        assert!(table.get(D::Wants).unwrap().contains(u) && table.get(D::Before).is_none());
        assert!(table.remove(D::Wants).is_some_and(|l| l.contains(u)));
        assert!(table.remove(D::Wants).is_none());
        assert_eq!(table.pop_first().map(|(d, _)| d), Some(sorted[0]));
        table.clear();
        assert!(table.is_empty() && table.pop_first().is_none());
    }
}
