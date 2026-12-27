//! `src/home/home-util.c`

use std::os::fd::OwnedFd;

use indexmap::IndexMap;
use sd_basic::env_util::secure_getenv;
use sd_basic::path_util::{empty_or_root, path_is_absolute, path_is_valid};
use sd_basic::time::{USEC_PER_MINUTE, USEC_PER_SEC, Usec};
use sd_basic::user_util::{
    NOBODY_GROUP_NAME, NOBODY_USER_NAME, ValidUserFlags, valid_user_group_name,
};
use sd_basic::{Errno, Result};
use sd_bus::Message;
use sd_shared::dns_domain::{DnsLabelFlags, dns_name_normalize};
use sd_userdb::user_record::{REBALANCE_WEIGHT_BACKING, REBALANCE_WEIGHT_DEFAULT};
use sd_userdb::{UserRecord, UserRecordMask};
use sd_varlink::json::{self, FormatFlags};

/// For UpdateEx()
pub const SD_HOMED_UPDATE_OFFLINE: u64 = 1 << 0;
pub const SD_HOMED_UPDATE_FLAGS_ALL: u64 = SD_HOMED_UPDATE_OFFLINE;

/// For CreateHomeEx()
pub const SD_HOMED_CREATE_FLAGS_ALL: u64 = 0;

pub const USER_DISK_SIZE_MIN: u64 = 5 * 1024 * 1024;
pub const USER_DISK_SIZE_MAX: u64 = 5 * 1024 * 1024 * 1024 * 1024;

/// How much of the free space a new home gets. Derived from the weights, so that a new home does not
/// require rebalancing at once.
pub const USER_DISK_SIZE_DEFAULT_PERCENT: u64 =
    100 * REBALANCE_WEIGHT_DEFAULT / (REBALANCE_WEIGHT_DEFAULT + REBALANCE_WEIGHT_BACKING);
const _: () = assert!(
    USER_DISK_SIZE_DEFAULT_PERCENT == 83,
    "the weights were changed by accident"
);

/// Many operations are slow due to cryptography, fsck, recursive chown() and so on.
pub const HOME_SLOW_BUS_CALL_TIMEOUT_USEC: Usec = 2 * USEC_PER_MINUTE;

/// How often to try again to deactivate a home.
pub const HOME_RETRY_DEACTIVATE_USEC: Usec = 15 * USEC_PER_SEC;

/// The files of a blob directory by name.
pub type BlobFds = IndexMap<String, OwnedFd>;

/// Stricter than what clients check with valid_user_group_name(), so that the rules can change here alone.
pub fn suitable_user_name(name: &str) -> bool {
    // NSS tells which users exist, but some names are well known, and the prefixes are ours and Debian's.
    valid_user_group_name(name, ValidUserFlags::empty())
        && !["root", "nobody", NOBODY_USER_NAME, NOBODY_GROUP_NAME].contains(&name)
        && !name.starts_with("systemd-")
        && !name.starts_with('_')
}

pub fn suitable_realm(realm: &str) -> Result<bool> {
    let normalized = match dns_name_normalize(realm, DnsLabelFlags::empty()) {
        Err(Errno::EINVAL) => return Ok(false),
        r => r?,
    };
    Ok(realm == normalized && !["", "."].contains(&realm))
}

pub fn suitable_image_path(path: &str) -> bool {
    !empty_or_root(Some(path)) && path_is_valid(path) && path_is_absolute(path)
}

/// Few, as protection against file systems of the kernel that are little tested, and since only these can be
/// resized.
pub fn supported_fstype(fstype: &str) -> bool {
    ["ext4", "btrfs", "xfs"].contains(&fstype)
}

/// The name and the realm of USER@REALM.
pub fn split_user_name_realm(t: &str) -> Result<(String, Option<String>)> {
    let (user_name, realm) = match t.split_once('@') {
        None => (t, None),
        Some((u, r)) => (u, Some(r)),
    };
    if !suitable_user_name(user_name) {
        return Err(Errno::EINVAL);
    }
    if let Some(realm) = realm
        && !suitable_realm(realm)?
    {
        return Err(Errno::EINVAL);
    }
    Ok((user_name.to_owned(), realm.map(str::to_owned)))
}

pub fn bus_message_append_secret(m: &mut Message, secret: &UserRecord) -> Result {
    if !secret.mask.contains(UserRecordMask::SECRET) {
        return m.append("{}");
    }
    let v = secret.json.get("secret").ok_or(Errno::EINVAL)?;
    let formatted = json::format(v, FormatFlags::empty())?;
    m.sensitive();
    m.append(formatted.as_str())
}

pub fn home_record_dir() -> String {
    secure_getenv("SYSTEMD_HOME_RECORD_DIR").unwrap_or_else(|| "/var/lib/systemd/home/".into())
}

pub fn home_system_blob_dir() -> String {
    secure_getenv("SYSTEMD_HOME_SYSTEM_BLOB_DIR")
        .unwrap_or_else(|| "/var/cache/systemd/home/".into())
}
