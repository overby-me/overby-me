//! What `--volatile=` and the kernel option `systemd.volatile=` ask for.

use crate::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_key_optional};
use crate::{Errno, Result};

crate::string_table! {
    /// Use [`VolatileMode::parse`] to have booleans understood as well.
    pub enum VolatileMode {
        No = "no",
        Yes = "yes",
        State = "state",
        Overlay = "overlay",
    }
}

impl VolatileMode {
    /// `volatile_mode_from_string()`.
    pub fn parse(s: &str) -> Option<Self> {
        Self::from_string_with_boolean(s, Self::Yes)
    }
}

/// `None` if the kernel command line does not mention it.
pub fn query_volatile_mode() -> Result<Option<VolatileMode>> {
    match proc_cmdline_get_key_optional("systemd.volatile", ProcCmdlineFlags::empty())? {
        None => Ok(None),
        Some(None) => Ok(Some(VolatileMode::Yes)),
        Some(Some(mode)) => VolatileMode::parse(&mode).map(Some).ok_or(Errno::EINVAL),
    }
}

#[cfg(test)]
mod tests {
    use super::VolatileMode;

    #[test]
    fn booleans_are_modes() {
        assert_eq!(VolatileMode::parse("1"), Some(VolatileMode::Yes));
        assert_eq!(VolatileMode::parse("off"), Some(VolatileMode::No));
        assert_eq!(VolatileMode::parse("overlay"), Some(VolatileMode::Overlay));
        assert_eq!(VolatileMode::parse("maybe"), None);
    }
}
