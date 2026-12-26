//! `src/basic/uid-classification.c`, see https://systemd.io/UIDS-GIDS.

use libc::{gid_t, uid_t};

use crate::Result;
use crate::user_util::UID_NOBODY;

pub const SYSTEM_ALLOC_UID_MIN: uid_t = 1;
pub const SYSTEM_UID_MAX: uid_t = 999;
pub const SYSTEM_ALLOC_GID_MIN: gid_t = 1;
pub const SYSTEM_GID_MAX: gid_t = 999;
pub const GREETER_UID_MIN: uid_t = 60578;
pub const GREETER_UID_MAX: uid_t = 60705;
pub const DYNAMIC_UID_MIN: uid_t = 61184;
pub const DYNAMIC_UID_MAX: uid_t = 65519;
pub const CONTAINER_UID_BASE_MIN: uid_t = 0x0008_0000;
pub const CONTAINER_UID_BASE_MAX: uid_t = 0x6fff_0000;
pub const CONTAINER_UID_MIN: uid_t = CONTAINER_UID_BASE_MIN;
/// Every container gets 64K.
pub const CONTAINER_UID_MAX: uid_t = CONTAINER_UID_BASE_MAX + 0xffff;
pub const FOREIGN_UID_BASE: uid_t = 0x7ffe_0000;
pub const FOREIGN_UID_MIN: uid_t = FOREIGN_UID_BASE;
pub const FOREIGN_UID_MAX: uid_t = FOREIGN_UID_BASE + 0xffff;

const _: () = assert!(
    CONTAINER_UID_BASE_MIN & 0xffff == 0
        && CONTAINER_UID_BASE_MAX & 0xffff == 0
        && FOREIGN_UID_BASE & 0xffff == 0,
    "ranges of 64K have to begin at a multiple of 64K"
);

pub fn uid_is_greeter(uid: uid_t) -> bool {
    (GREETER_UID_MIN..=GREETER_UID_MAX).contains(&uid)
}

pub fn uid_is_dynamic(uid: uid_t) -> bool {
    (DYNAMIC_UID_MIN..=DYNAMIC_UID_MAX).contains(&uid)
}

pub fn gid_is_dynamic(gid: gid_t) -> bool {
    uid_is_dynamic(gid)
}

pub fn uid_is_container(uid: uid_t) -> bool {
    (CONTAINER_UID_MIN..=CONTAINER_UID_MAX).contains(&uid)
}

pub fn gid_is_container(gid: gid_t) -> bool {
    uid_is_container(gid)
}

pub fn uid_is_foreign(uid: uid_t) -> bool {
    (FOREIGN_UID_MIN..=FOREIGN_UID_MAX).contains(&uid)
}

pub fn gid_is_foreign(gid: gid_t) -> bool {
    uid_is_foreign(gid)
}

pub fn uid_is_transient(uid: uid_t) -> bool {
    uid_is_container(uid) || uid_is_dynamic(uid)
}

pub fn gid_is_transient(gid: gid_t) -> bool {
    uid_is_transient(gid)
}

/// Where system users are allocated from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UgidAllocationRange {
    pub system_alloc_uid_min: uid_t,
    pub system_uid_max: uid_t,
    pub system_alloc_gid_min: gid_t,
    pub system_gid_max: gid_t,
}

const DEFAULT_UGID_ALLOCATION_RANGE: UgidAllocationRange = UgidAllocationRange {
    system_alloc_uid_min: SYSTEM_ALLOC_UID_MIN,
    system_uid_max: SYSTEM_UID_MAX,
    system_alloc_gid_min: SYSTEM_ALLOC_GID_MIN,
    system_gid_max: SYSTEM_GID_MAX,
};

/// Always the boundaries fixed at build time, since upstream only looks at /etc/login.defs with
/// `compat-mutable-uid-boundaries`, which is off by default.
pub fn read_login_defs(_path: Option<&str>, _root: Option<&str>) -> Result<UgidAllocationRange> {
    Ok(DEFAULT_UGID_ALLOCATION_RANGE)
}

pub fn acquire_ugid_allocation_range() -> UgidAllocationRange {
    DEFAULT_UGID_ALLOCATION_RANGE
}

pub fn uid_is_system(uid: uid_t) -> bool {
    uid <= acquire_ugid_allocation_range().system_uid_max
}

pub fn gid_is_system(gid: gid_t) -> bool {
    gid <= acquire_ugid_allocation_range().system_gid_max
}

/// Whether what the user logs goes to the system journal.
pub fn uid_for_system_journal(uid: uid_t) -> bool {
    uid_is_system(uid)
        || uid_is_dynamic(uid)
        || uid_is_greeter(uid)
        || uid == UID_NOBODY
        || uid_is_container(uid)
        || uid_is_foreign(uid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes() {
        assert!(uid_is_system(0) && uid_is_system(999) && !uid_is_system(1000));
        assert!(uid_is_dynamic(61184) && !uid_is_dynamic(65520) && uid_is_greeter(60578));
        assert!(uid_is_container(0x6fff_ffff) && !uid_is_container(0x7000_0000));
        assert!(uid_is_foreign(0x7ffe_ffff) && !uid_is_foreign(0x7fff_0000));
        assert!(uid_for_system_journal(65534) && !uid_for_system_journal(1000));
        let defs = read_login_defs(Some("/dev/null"), None).unwrap();
        assert_eq!(
            (defs.system_alloc_uid_min, defs.system_uid_max),
            (SYSTEM_ALLOC_UID_MIN, SYSTEM_UID_MAX)
        );
        assert_eq!(acquire_ugid_allocation_range(), defs);
    }
}
