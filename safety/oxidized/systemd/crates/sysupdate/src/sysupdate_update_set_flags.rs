//! `src/sysupdate/sysupdate-update-set-flags.c`: the state of a version.

use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::{Errno, Result};
use sd_shared::ansi_color::{
    ansi_grey, ansi_highlight, ansi_highlight_cyan, ansi_highlight_green, ansi_highlight_grey,
    ansi_highlight_magenta, ansi_highlight_yellow,
};
use sd_shared::log_error_synthetic;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct UpdateSetFlags: u32 {
        const NEWEST = 1 << 0;
        const AVAILABLE = 1 << 1;
        const INSTALLED = 1 << 2;
        const OBSOLETE = 1 << 3;
        const PROTECTED = 1 << 4;
        const INCOMPLETE = 1 << 5;
        const PARTIAL = 1 << 6;
        const PENDING = 1 << 7;
    }
}

use UpdateSetFlags as F;

/// The newest version that is available, and not installed.
fn is_candidate(flags: F) -> bool {
    flags & (F::AVAILABLE | F::INSTALLED | F::NEWEST | F::OBSOLETE) == F::AVAILABLE | F::NEWEST
}

pub fn update_set_flags_to_color(flags: F) -> Option<&'static str> {
    if flags.is_empty() || flags.contains(F::OBSOLETE) {
        Some(if flags.contains(F::NEWEST) {
            ansi_highlight_grey()
        } else {
            ansi_grey()
        })
    } else if flags.intersects(F::PARTIAL | F::PENDING) {
        Some(ansi_highlight_cyan())
    } else if flags.contains(F::INSTALLED | F::INCOMPLETE) {
        Some(ansi_highlight_yellow())
    } else if flags.contains(F::INSTALLED | F::NEWEST) {
        Some(ansi_highlight())
    } else if flags.contains(F::INSTALLED | F::PROTECTED) {
        Some(ansi_highlight_magenta())
    } else if is_candidate(flags) {
        Some(ansi_highlight_green())
    } else {
        None
    }
}

pub fn update_set_flags_to_glyph(flags: F) -> &'static str {
    if flags.is_empty() || flags.contains(F::OBSOLETE) {
        glyph(Glyph::MultiplicationSign)
    } else if flags.intersects(F::PARTIAL | F::PENDING) {
        glyph(Glyph::Download)
    } else if flags.contains(F::INSTALLED | F::NEWEST) {
        glyph(Glyph::BlackCircle)
    } else if flags.contains(F::INSTALLED | F::PROTECTED) {
        glyph(Glyph::WhiteCircle)
    } else if is_candidate(flags) {
        glyph(Glyph::CircleArrow)
    } else {
        " "
    }
}

/// `None` for the combinations at which upstream aborts. They do occur: a pending version can be older
/// than one that is installed, for example.
fn update_set_flags_to_name(flags: F) -> Option<&'static str> {
    let f = |flag| flags.contains(flag);
    if flags.is_empty() {
        return Some("n/a");
    }
    if flags.intersects(F::PARTIAL | F::PENDING) {
        return match f(F::INSTALLED | F::NEWEST) && !flags.intersects(F::OBSOLETE | F::INCOMPLETE) {
            true if f(F::PARTIAL) => Some("current+partial"),
            true => Some("current+pending"),
            false => None,
        };
    }
    if !f(F::INSTALLED) {
        return match (f(F::AVAILABLE), f(F::OBSOLETE)) {
            (true, _) if f(F::INCOMPLETE) => None,
            (true, true) => Some("available+obsolete"),
            (true, false) if f(F::NEWEST) => Some("candidate"),
            (true, false) => Some("available"),
            (false, _) => None,
        };
    }
    Some(match (f(F::OBSOLETE), f(F::INCOMPLETE)) {
        (false, false) if f(F::NEWEST) => "current",
        (false, false) if f(F::PROTECTED) => "protected",
        (false, false) => "installed",
        (false, true) if f(F::NEWEST) => "current+incomplete",
        (false, true) if f(F::PROTECTED) => "protected+incomplete",
        (false, true) => "installed+incomplete",
        (true, false) if f(F::NEWEST) => "current+obsolete",
        (true, false) if f(F::PROTECTED) => "protected+obsolete",
        (true, false) => "installed+obsolete",
        (true, true) if f(F::NEWEST) => "current+obsolete+incomplete",
        (true, true) if f(F::PROTECTED) => "protected+obsolete+incomplete",
        (true, true) => "installed+obsolete+incomplete",
    })
}

/// Logs an error if there is no name for the state of the version.
pub fn update_set_flags_to_string(flags: F, version: &str) -> Result<&'static str> {
    update_set_flags_to_name(flags).ok_or_else(|| {
        log_error_synthetic!(
            Errno::EINVAL,
            "Version '{version}' is in an unexpected state ({}), refusing.",
            flags
                .iter_names()
                .map(|(name, _)| name.to_ascii_lowercase())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combinations_have_the_names_of_the_table() {
        let i = F::INSTALLED;
        for (flags, s) in [
            (F::empty(), "n/a"),
            (i | F::AVAILABLE | F::NEWEST | F::PROTECTED, "current"),
            (i | F::PENDING | F::NEWEST, "current+pending"),
            (i | F::PENDING | F::PARTIAL | F::NEWEST, "current+partial"),
            (F::AVAILABLE | F::NEWEST | F::PROTECTED, "candidate"),
            (i | F::AVAILABLE, "installed"),
            (i | F::PROTECTED, "protected"),
            (F::AVAILABLE | F::PROTECTED, "available"),
            (
                i | F::PROTECTED | F::NEWEST | F::INCOMPLETE,
                "current+incomplete",
            ),
            (i | F::PROTECTED | F::INCOMPLETE, "protected+incomplete"),
            (F::AVAILABLE | F::OBSOLETE | F::NEWEST, "available+obsolete"),
            (
                i | F::OBSOLETE | F::INCOMPLETE,
                "installed+obsolete+incomplete",
            ),
        ] {
            assert_eq!(update_set_flags_to_string(flags, "1"), Ok(s));
        }
        for flags in [
            i | F::PENDING,
            i | F::PARTIAL | F::NEWEST | F::OBSOLETE,
            F::AVAILABLE | F::INCOMPLETE,
            F::NEWEST,
        ] {
            assert_eq!(update_set_flags_to_string(flags, "1"), Err(Errno::EINVAL));
        }
    }
}
