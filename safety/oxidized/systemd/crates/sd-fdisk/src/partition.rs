//! `partition.c`: what is said about a partition, by a table or for it.

use sd_basic::id128::Id128;

/// What is `None` is not changed in an existing partition. A new one gets a random UUID, and the type of Linux file systems.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FdiskPartition {
    /// From 0 on.
    pub partno: Option<usize>,
    pub start: Option<u64>,
    pub size: Option<u64>,
    pub type_: Option<Id128>,
    pub uuid: Option<Id128>,
    /// UTF-8, of which 36 characters are used. From a table it can be anything, also half of a surrogate pair.
    pub name: Option<Vec<u8>>,
    /// Numbers of bits from 48 on, and `RequiredPartition`, `NoBlockIOProtocol` and `LegacyBIOSBootable`, with commas or spaces.
    pub attrs: Option<String>,
    /// Takes the size of a new partition as it is, without aligning its end.
    pub size_explicit: bool,
    /// Uses the first free number instead of `partno`.
    pub partno_follow_default: bool,
}

impl FdiskPartition {
    /// The last sector.
    pub fn end(&self) -> Option<u64> {
        let (start, size) = (self.start?, self.size?);
        Some(start.wrapping_add(size).wrapping_sub((size != 0).into()))
    }

    /// The name. `None` also if it is empty.
    pub fn label(&self) -> Option<String> {
        let name = self.name.as_deref().filter(|name| !name.is_empty())?;
        Some(String::from_utf8_lossy(name).into_owned())
    }
}
