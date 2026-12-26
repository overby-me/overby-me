use crate::extract_word::{ExtractFlags, extract_first_word};
use crate::namespace_util::NAMESPACE_INFO;
use crate::{Errno, Result};

pub const NAMESPACE_FLAGS_ALL: u64 = (libc::CLONE_NEWCGROUP
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWNET
    | libc::CLONE_NEWNS
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWUSER
    | libc::CLONE_NEWUTS
    | libc::CLONE_NEWTIME) as u64;

/// Marks a set of namespaces that was not configured.
pub const NAMESPACE_FLAGS_INITIAL: u64 = u64::MAX;

/// A list of names such as `mnt` and `net`.
pub fn namespace_flags_from_string(name: &str) -> Result<u64> {
    let mut flags = 0;
    let mut p = Some(name);
    while let Some(word) = extract_first_word(&mut p, None, ExtractFlags::empty())? {
        flags |= NAMESPACE_INFO
            .iter()
            .find(|i| i.proc_name == word)
            .ok_or(Errno::EINVAL)?
            .clone_flag as u64;
    }
    Ok(flags)
}

pub fn namespace_flags_to_strv(flags: u64) -> Vec<String> {
    NAMESPACE_INFO
        .iter()
        .filter(|i| flags & i.clone_flag as u64 != 0)
        .map(|i| i.proc_name.to_string())
        .collect()
}

pub fn namespace_flags_to_string(flags: u64) -> String {
    namespace_flags_to_strv(flags).join(" ")
}

pub fn namespace_single_flag_to_string(flag: u64) -> Option<&'static str> {
    NAMESPACE_INFO
        .iter()
        .find(|i| i.clone_flag as u64 == flag)
        .map(|i| i.proc_name)
}

#[cfg(test)]
#[path = "tests/nsflags.rs"]
mod tests;
