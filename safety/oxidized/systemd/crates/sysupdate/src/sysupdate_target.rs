//! `src/sysupdate/sysupdate-target.c`: what can be updated on its own.

use sd_basic::os_util::ImageClass;
use sd_basic::string_table;

string_table! {
    /// The order is that of the lists of targets.
    pub enum TargetClass {
        Machine = "machine",
        Portable = "portable",
        Sysext = "sysext",
        Confext = "confext",
        Host = "host",
        Component = "component",
    }
}

impl TargetClass {
    /// The classes of disk images are targets as well.
    pub fn image_class(self) -> Option<ImageClass> {
        match self {
            Self::Machine => Some(ImageClass::Machine),
            Self::Portable => Some(ImageClass::Portable),
            Self::Sysext => Some(ImageClass::Sysext),
            Self::Confext => Some(ImageClass::Confext),
            Self::Host | Self::Component => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TargetIdentifier {
    pub class: TargetClass,
    /// `None` only for the host.
    pub name: Option<String>,
}
