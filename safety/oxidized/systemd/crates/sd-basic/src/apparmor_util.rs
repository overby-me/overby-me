//! `src/shared/apparmor-util.c`, and what systemd has libapparmor do: profiles that it changes to, and the compiled ones that PID 1 loads.
//!
//! libapparmor is under version 2.1 of the LGPL only, so nothing here comes from its sources. The rules are from its manual pages,
//! aa_change_profile(2), aa_features(3), aa_policy_cache(3), aa_kernel_interface(3) and apparmor_parser(8), from the interface of the kernel in
//! `/sys/kernel/security/apparmor` and `/proc/PID/attr/apparmor`, and from runs of libapparmor 5.0.2 in strace, on directories made for
//! that. Whatever only such a run shows says "seen".
//!
//! Without [`HAVE_APPARMOR`] nothing here does anything, as in a build of upstream's with -Dapparmor=disabled.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use nix::unistd::write;

use crate::config::HAVE_APPARMOR;
use crate::errno::errno_of;
use crate::fileio::read_boolean_file;
use crate::{Errno, Result};

const SECURITYFS: &str = "/sys/kernel/security/apparmor";
/// Below a cache's directory: what it was compiled for, see apparmor_parser(8).
const FEATURES: &str = ".features";
/// Features have about 3 KiB, a policy some megabytes at most.
const FEATURES_MAX: usize = 1024 * 1024;
const DEPTH_MAX: usize = 32;

pub fn mac_apparmor_use() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    if !HAVE_APPARMOR {
        return false;
    }
    *CACHED.get_or_init(
        || match read_boolean_file("/sys/module/apparmor/parameters/enabled") {
            Ok(enabled) => enabled,
            Err(e) => {
                if e != Errno::ENOENT {
                    log_debug_errno!(
                        e,
                        "Failed to read and parse /sys/module/apparmor/parameters/enabled, assuming AppArmor is not available"
                    );
                }
                false
            }
        },
    )
}

/// The command is seen, and that it has to come with one write.
fn write_attribute(name: &str, command: &str, profile: &str) -> Result {
    let path = format!("/proc/thread-self/attr/apparmor/{name}");
    let file = open(
        path.as_str(),
        OFlag::O_WRONLY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )?;
    write(&file, format!("{command} {profile}").as_bytes()).map(drop)
}

/// The profile that this thread changes to when it executes something. `ENOENT` if there is no such profile, aa_change_profile(2).
pub fn change_onexec(profile: &str) -> Result {
    write_attribute("exec", "exec", profile)
}

/// Changes this thread to a profile at once.
pub fn change_profile(profile: &str) -> Result {
    write_attribute("current", "changeprofile", profile)
}

fn read(path: &Path) -> Result<Vec<u8>> {
    fs::read(path).map_err(|e| errno_of(&e))
}

/// The names in a directory in the order of their bytes, without hidden ones: seen.
fn entries(directory: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(directory).map_err(|e| errno_of(&e))? {
        let entry = entry.map_err(|e| errno_of(&e))?;
        if !entry.file_name().as_encoded_bytes().starts_with(b".") {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

/// What a kernel supports, as text.
pub struct Features(Vec<u8>);

impl Features {
    pub fn from_kernel() -> Result<Self> {
        Self::from_directory(Path::new(SECURITYFS).join("features").as_path())
    }

    /// aa_features(3): "information is based upon the files AppArmor represents in securityfs [...] may be parsed and turned into a string".
    /// How is seen: a file is `name {contents}`, a directory `name {what is in it}`, with a newline after each.
    fn from_directory(directory: &Path) -> Result<Self> {
        let mut text = Vec::new();
        Self::add(&mut text, directory, 0)?;
        Ok(Self(text))
    }

    fn add(text: &mut Vec<u8>, directory: &Path, depth: usize) -> Result {
        if depth > DEPTH_MAX {
            return Err(Errno::ELOOP);
        }
        for path in entries(directory)? {
            text.extend(path.file_name().unwrap_or_default().as_encoded_bytes());
            text.extend(b" {");
            if path.is_dir() {
                Self::add(text, &path, depth + 1)?;
            } else {
                text.extend(read(&path)?);
            }
            text.extend(b"}\n");
            if text.len() > FEATURES_MAX {
                return Err(Errno::ENOBUFS);
            }
        }
        Ok(())
    }

    /// Whether there is a file or a directory with these names.
    fn has(&self, path: &[&str]) -> bool {
        let mut open = Vec::new();
        let mut name = Vec::new();
        for c in &self.0 {
            match c {
                b'{' => {
                    open.push(std::mem::take(&mut name));
                    if open
                        .iter()
                        .map(|n| n.trim_ascii())
                        .eq(path.iter().map(|n| n.as_bytes()))
                    {
                        return true;
                    }
                }
                b'}' => {
                    open.pop();
                    name.clear();
                }
                b'\n' => name.clear(),
                c => name.push(*c),
            }
        }
        false
    }

    /// The profiles in `directory` that were compiled for a kernel with these features. `ENOENT` if there are none.
    ///
    /// Each set of features has a directory in there, whose name is seen to be `HASH.NUMBER`. aa_features(3) calls the way to that hash "internal
    /// to libapparmor and subject to change", so this looks for the directory by what it says it is for. The library compares that as well,
    /// byte by byte: seen.
    pub fn policy_cache(&self, directory: &str) -> Result<PolicyCache> {
        entries(Path::new(directory))?
            .into_iter()
            .filter(|path| is_cache_name(path) && !path.is_symlink())
            .find(|path| read(&path.join(FEATURES)).is_ok_and(|f| f == self.0))
            .map(|path| PolicyCache {
                path,
                whole_files: self.has(&["policy", "set_load"]),
            })
            .ok_or(Errno::ENOENT)
    }
}

/// Eight hexadecimal digits, a dot and a number: seen.
fn is_cache_name(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str());
    name.and_then(|n| n.split_once('.'))
        .is_some_and(|(hash, n)| {
            hash.len() == 8
                && hash.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
                && !n.is_empty()
                && n.bytes().all(|c| c.is_ascii_digit())
        })
}

/// A file has one compiled profile after the other. Each begins like this, and for an old kernel the library divides it there: seen.
const PROFILE_START: &[u8] = b"\x04\x08\x00version\x00";

fn profiles(policy: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = policy;
    std::iter::from_fn(move || {
        let find = |s: &[u8]| {
            s.windows(PROFILE_START.len())
                .position(|w| w == PROFILE_START)
        };
        // Whatever is in front of the first one belongs to it.
        let from = find(rest).map_or(rest.len(), |n| n + PROFILE_START.len());
        let end = find(&rest[from..]).map_or(rest.len(), |n| from + n);
        let (profile, r) = rest.split_at(end);
        rest = r;
        (!profile.is_empty()).then_some(profile)
    })
}

/// A directory with compiled profiles for a set of features.
#[derive(Debug)]
pub struct PolicyCache {
    path: PathBuf,
    /// A kernel with `policy/set_load` takes all profiles of a file at once: seen. It has to, since the bytes that a profile begins with are in
    /// some of them, too.
    whole_files: bool,
}

impl PolicyCache {
    pub fn path(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    /// Loads all profiles into the kernel, in place of those of the same names.
    pub fn replace_all(&self) -> Result {
        self.replace_all_in(Path::new(SECURITYFS))
    }

    /// Regular files that are not empty, one after the other until there is an error, in one write to `.replace` or one for each profile: seen.
    fn replace_all_in(&self, interface: &Path) -> Result {
        for path in entries(&self.path)? {
            let st = path.symlink_metadata().map_err(|e| errno_of(&e))?;
            if !st.is_file() || st.len() == 0 {
                continue;
            }
            let policy = read(&path)?;
            let file = File::options()
                .write(true)
                .open(interface.join(".replace"))
                .map_err(|e| errno_of(&e))?;
            let parts: Vec<&[u8]> = if self.whole_files {
                vec![&policy]
            } else {
                profiles(&policy).collect()
            };
            for part in parts {
                if write(&file, part)? != part.len() {
                    return Err(Errno::EIO);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "tests/apparmor_util.rs"]
mod tests;
