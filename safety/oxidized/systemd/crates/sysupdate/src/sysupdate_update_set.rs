//! `src/sysupdate/sysupdate-update-set.c`: all there is of one version.

use std::cmp::Ordering;
use std::rc::Rc;

use sd_basic::string_util::strverscmp_improved;

use crate::sysupdate_instance::Instance;
use crate::sysupdate_update_set_flags::UpdateSetFlags;

pub struct UpdateSet {
    pub flags: UpdateSetFlags,
    pub version: String,
    /// One for each enabled transfer, in their order. `None` where it is missing.
    pub instances: Vec<Option<Rc<Instance>>>,
}

/// The newest version first.
pub fn update_set_cmp(a: &UpdateSet, b: &UpdateSet) -> Ordering {
    strverscmp_improved(&b.version, &a.version)
}
