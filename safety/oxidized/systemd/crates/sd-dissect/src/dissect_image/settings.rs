//! The part of dissect-image.c about what is known about an image from elsewhere: verity settings and filters.

use std::os::fd::BorrowedFd;

use nix::unistd::{AccessFlags, access};
use sd_basic::env_util::secure_getenv_bool;
use sd_basic::errno::errno_is_xattr_absent;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fileio::{read_full_file, read_one_line_file};
use sd_basic::glob_util::fnmatch;
use sd_basic::gpt::{
    PartitionDesignator, partition_verity_hash_of, partition_verity_sig_of,
    partition_verity_to_data,
};
use sd_basic::hexdecoct::{hexmem, unhexmem};
use sd_basic::path_util::is_device_path;
use sd_basic::xattr_util::getxattr_malloc;
use sd_basic::{Errno, Result};

use super::probe::acquire_sig_for_roothash;
use super::{DissectedImage, ImageFilter, VeritySettings};

use PartitionDesignator as P;

/// Verity partitions are assumed to have the label of the data that they are for, so that what selects that selects
/// them too.
pub fn image_filter_test(filter: Option<&ImageFilter>, d: Option<P>, label: Option<&str>) -> bool {
    let (Some(filter), Some(d)) = (filter, d) else {
        return true;
    };
    let of = |d: P| filter.pattern[d as usize].as_deref();
    let Some(pattern) = of(d).or_else(|| of(partition_verity_to_data(d)?)) else {
        return true;
    };
    fnmatch(pattern, label.unwrap_or_default(), libc::FNM_NOESCAPE)
}

/// `designator=pattern`, several separated by colons. `None` if there is nothing in it.
pub fn image_filter_parse(s: &str) -> Result<Option<ImageFilter>> {
    if s.is_empty() {
        return Ok(None);
    }
    let flags = ExtractFlags::UNQUOTE | ExtractFlags::DONT_COALESCE_SEPARATORS;
    let mut f: Option<ImageFilter> = None;
    let mut rest = Some(s);
    while let Some(word) = extract_first_word(&mut rest, Some(":"), flags)
        .map_err(|e| log_debug_errno!(e, "Failed to extract word"))?
    {
        let mut x = Some(word.as_str());
        let mut next = || {
            extract_first_word(&mut x, Some("="), flags)
                .map_err(|e| log_debug_errno!(e, "Failed to extract designator"))
        };
        let (designator, pattern) = (next()?, next()?);
        let (Some(designator), Some(pattern), true) =
            (designator, pattern, x.is_none_or(str::is_empty))
        else {
            log_debug!("Unable to split: {word}");
            return Err(Errno::EINVAL);
        };
        let Some(d) = P::from_string(&designator) else {
            log_debug_errno_field!(
                Errno::EINVAL,
                "Failed to parse partition designator: {designator}"
            );
            return Err(Errno::EINVAL);
        };
        let slot = &mut f.get_or_insert_default().pattern[d as usize];
        if slot.is_some() {
            log_debug!("Duplicate pattern for '{d}', refusing.");
            return Err(Errno::EINVAL);
        }
        *slot = Some(pattern);
    }
    Ok(f)
}

/// The file next to the image that has something about it.
fn build_auxiliary_path(image: &str, suffix: &str) -> String {
    format!("{}{suffix}", image.strip_suffix(".raw").unwrap_or(image))
}

fn enabled_by_env(name: &str) -> bool {
    match secure_getenv_bool(name) {
        Ok(b) => b,
        Err(e) => {
            if e != Errno::ENXIO {
                log_debug_errno!(e, "Failed to parse ${name}, ignoring");
            }
            true
        }
    }
}

fn none_if_missing<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Ok(t) => Ok(Some(t)),
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(e),
    }
}

/// From an extended attribute of the image, or from a file next to it.
fn read_root_hash(image: &str, xattr: &str, suffix: &str) -> Result<Option<String>> {
    match getxattr_malloc(image, xattr) {
        // Decoding it would fail with this as well.
        Ok(v) => String::from_utf8(v).ok().ok_or(Errno::EINVAL).map(Some),
        Err(e) if errno_is_xattr_absent(e) => {
            none_if_missing(read_one_line_file(&build_auxiliary_path(image, suffix)))
        }
        Err(e) => Err(e),
    }
}

fn read_signature(path: &str) -> Result<Option<Vec<u8>>> {
    let sig = none_if_missing(read_full_file(path))?;
    if sig.as_ref().is_some_and(Vec::is_empty) {
        Err(Errno::EINVAL)
    } else {
        Ok(sig)
    }
}

/// Fills in what is not set from extended attributes and files next to the image, of which those for the root come
/// first and those for /usr second. The two paths are of files that have the root hash and its signature, and are
/// used instead. `false` if the image is one for which nothing is looked up.
pub fn verity_settings_load(
    verity: &mut VeritySettings,
    image: &str,
    root_hash_path: Option<&str>,
    root_hash_sig_path: Option<&str>,
) -> Result<bool> {
    if is_device_path(image) || !enabled_by_env("SYSTEMD_DISSECT_VERITY_SIDECAR") {
        return Ok(false);
    }
    let mut designator = verity.designator;

    let mut root_hash = Vec::new();
    if verity.root_hash.is_empty() {
        let mut text = None;
        if let Some(path) = root_hash_path {
            text = Some(read_one_line_file(path)?);
            designator.get_or_insert(P::Root);
        } else {
            // "roothash" refers to the root of the Merkle tree, and by coincidence to the root file system. By that
            // logic the one for /usr is the "usrhash".
            for (d, xattr, suffix) in [
                (P::Root, "user.verity.roothash", ".roothash"),
                (P::Usr, "user.verity.usrhash", ".usrhash"),
            ] {
                if text.is_none() && designator.is_none_or(|x| x == d) {
                    text = read_root_hash(image, xattr, suffix)?;
                    if text.is_some() {
                        designator = Some(d);
                    }
                }
            }
        }
        if let Some(text) = text {
            root_hash = unhexmem(text)?;
            if root_hash.len() < 16 {
                return Err(Errno::EINVAL);
            }
        }
    }

    let mut root_hash_sig = None;
    if !(root_hash.is_empty() && verity.root_hash.is_empty()) && verity.root_hash_sig.is_empty() {
        if let Some(path) = root_hash_sig_path {
            root_hash_sig = read_signature(path)?;
            designator.get_or_insert(P::Root);
        } else {
            // The suffix is the one that RFC 5751 recommends.
            for (d, suffix) in [(P::Root, ".roothash.p7s"), (P::Usr, ".usrhash.p7s")] {
                if root_hash_sig.is_none() && designator.is_none_or(|x| x == d) {
                    root_hash_sig = read_signature(&build_auxiliary_path(image, suffix))?;
                    if root_hash_sig.is_some() {
                        designator = Some(d);
                    }
                }
            }
        }
    }

    let mut data_path = None;
    if verity.data_path.is_none() {
        let p = build_auxiliary_path(image, ".verity");
        data_path = none_if_missing(access(p.as_str(), AccessFlags::F_OK))?.map(|()| p);
    }

    if !root_hash.is_empty() {
        verity.root_hash = root_hash;
    }
    if let Some(sig) = root_hash_sig {
        verity.root_hash_sig = sig;
    }
    if data_path.is_some() {
        verity.data_path = data_path;
    }
    if verity.designator.is_none() {
        verity.designator = designator;
    }
    Ok(true)
}

pub fn verity_settings_set(settings: Option<&VeritySettings>) -> bool {
    settings.is_some_and(|s| {
        !s.root_hash.is_empty() || !s.root_hash_sig.is_empty() || s.data_path.is_some()
    })
}

/// Whether the settings suffice for that partition.
pub fn verity_settings_data_covers(verity: Option<&VeritySettings>, d: P) -> bool {
    verity.is_some_and(|v| {
        v.designator.unwrap_or(P::Root) == d && !v.root_hash.is_empty() && v.data_path.is_some()
    })
}

/// The partition with hashes that was meant, or that was found if none was, if all is there for it.
fn verity_data_partition(m: &DissectedImage, verity: &VeritySettings) -> Option<P> {
    let has_hashes = |d: &P| partition_verity_hash_of(*d).is_some_and(|dv| m.partition(dv).found);
    let dd = match verity.designator {
        Some(d) => d,
        None => [P::Root, P::Usr].into_iter().find(has_hashes)?,
    };
    (m.partition(dd).found && has_hashes(&dd)).then_some(dd)
}

/// Reads the signature partition of the image, and returns whether there was anything in it. `EINVAL` if it is for
/// another root hash than the one in the settings.
pub fn dissected_image_load_verity_sig_partition(
    m: &mut DissectedImage,
    fd: BorrowedFd,
    verity: &mut VeritySettings,
) -> Result<bool> {
    if !verity.root_hash.is_empty() && !verity.root_hash_sig.is_empty()
        || !enabled_by_env("SYSTEMD_DISSECT_VERITY_EMBEDDED")
    {
        return Ok(false);
    }
    let Some(dd) = verity_data_partition(m, verity) else {
        return Ok(false);
    };
    let Some(p) = partition_verity_sig_of(dd)
        .map(|ds| m.partition(ds))
        .filter(|p| p.found)
    else {
        return Ok(false);
    };

    let (root_hash, root_hash_sig) = acquire_sig_for_roothash(fd, p.offset, p.size)?;
    if !verity.root_hash.is_empty() && verity.root_hash != root_hash {
        log_debug!(
            "Root hash in signature JSON data ({}) doesn't match configured hash ({}).",
            hexmem(&root_hash),
            hexmem(&verity.root_hash)
        );
        return Err(Errno::EINVAL);
    }

    verity.root_hash = root_hash;
    verity.root_hash_sig = root_hash_sig;
    verity.designator = Some(dd);
    m.verity_ready = true;
    m.verity_sig_ready = true;
    m.partition_mut(dd).rw = false;
    Ok(true)
}

/// By the Discoverable Partitions Specification the UUIDs of data and hashes are the two halves of the root hash. An
/// image can claim anything that way, so this is for measuring what is used rather than for trusting it. Returns
/// whether there is a root hash now that was not there before.
pub fn dissected_image_guess_verity_roothash(
    m: &mut DissectedImage,
    verity: &mut VeritySettings,
) -> Result<bool> {
    if !verity.root_hash.is_empty() || !enabled_by_env("SYSTEMD_DISSECT_VERITY_GUESS") {
        return Ok(false);
    }
    let Some(dd) = verity_data_partition(m, verity) else {
        return Ok(false);
    };
    let Some(dv) = partition_verity_hash_of(dd) else {
        return Ok(false);
    };
    verity.root_hash = [m.partition(dd).uuid.bytes, m.partition(dv).uuid.bytes].concat();
    verity.designator = Some(dd);
    m.verity_ready = true;
    m.partition_mut(dd).rw = false;
    Ok(true)
}

/// Whether the partition could have verity data, to decide whether to show that column at all.
pub fn dissected_image_verity_candidate(image: &DissectedImage, d: P) -> bool {
    if image.single_file_system {
        d == P::Root && image.has_verity
    } else {
        partition_verity_hash_of(d).is_some()
    }
}

fn companion_ready(image: &DissectedImage, d: P, companion: Option<P>) -> bool {
    if image.single_file_system {
        d == P::Root
    } else {
        companion.is_some_and(|k| image.partition(k).found)
    }
}

/// Whether there is verity data for the partition that can be activated.
pub fn dissected_image_verity_ready(image: &DissectedImage, d: P) -> bool {
    image.verity_ready && companion_ready(image, d, partition_verity_hash_of(d))
}

pub fn dissected_image_verity_sig_ready(image: &DissectedImage, d: P) -> bool {
    image.verity_sig_ready && companion_ready(image, d, partition_verity_sig_of(d))
}
