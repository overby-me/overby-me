//! `src/libsystemd/sd-device/device-filter.c`

use indexmap::{IndexMap, IndexSet};
use sd_basic::glob_util::fnmatch;
use sd_basic::path_util::path_startswith;
use sd_basic::strv::strv_fnmatch_or_empty;

use crate::Device;

/// Names, or patterns for them, with patterns for the value.
pub(crate) type MatchMap = IndexMap<String, Vec<String>>;

/// Adds a pattern. None at all stands for any value, or with `clear_on_null`
/// also replaces those added before. Returns false if that changes nothing.
pub(crate) fn update_match_strv(
    map: &mut MatchMap,
    key: &str,
    value: Option<&str>,
    clear_on_null: bool,
) -> bool {
    let Some(strv) = map.get_mut(key) else {
        map.insert(
            key.to_owned(),
            value.map(str::to_owned).into_iter().collect(),
        );
        return true;
    };
    match value {
        None if strv.is_empty() || !clear_on_null => return false,
        None => strv.clear(),
        Some(value) if strv.iter().any(|v| v == value) => return false,
        Some(value) => strv.push(value.to_owned()),
    }
    true
}

/// `set_fnmatch()`
pub(crate) fn set_fnmatch(
    include: &IndexSet<String>,
    exclude: &IndexSet<String>,
    needle: &str,
) -> bool {
    let matches = |patterns: &IndexSet<String>| patterns.iter().any(|p| fnmatch(p, needle, 0));
    !matches(exclude) && (include.is_empty() || matches(include))
}

impl Device {
    fn match_sysattr_value(&self, sysattr: &str, patterns: &[String]) -> bool {
        self.sysattr_value(sysattr)
            .is_ok_and(|value| strv_fnmatch_or_empty(patterns, &value, 0))
    }

    pub(crate) fn match_sysattr(
        &self,
        match_sysattr: &MatchMap,
        nomatch_sysattr: &MatchMap,
    ) -> bool {
        match_sysattr
            .iter()
            .all(|(sysattr, patterns)| self.match_sysattr_value(sysattr, patterns))
            && !nomatch_sysattr
                .iter()
                .any(|(sysattr, patterns)| self.match_sysattr_value(sysattr, patterns))
    }

    pub(crate) fn match_parent(
        &self,
        match_parent: &IndexSet<String>,
        nomatch_parent: &IndexSet<String>,
    ) -> bool {
        let syspath = self.syspath();
        let is_below = |parents: &IndexSet<String>| {
            parents
                .iter()
                .any(|p| path_startswith(&syspath, p).is_some())
        };
        !is_below(nomatch_parent) && (match_parent.is_empty() || is_below(match_parent))
    }
}
