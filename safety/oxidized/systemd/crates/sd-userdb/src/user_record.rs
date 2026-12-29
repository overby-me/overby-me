//! `src/shared/user-record.c`: records about users as JSON objects, see docs/USER_RECORD.md.

use indexmap::IndexMap;
use libc::{gid_t, mode_t, uid_t};
use sd_basic::capability_util::capability_from_name;
use sd_basic::cgroup_util::{CGROUP_WEIGHT_MAX, CGROUP_WEIGHT_MIN};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::hexdecoct::unbase64mem;
use sd_basic::hostname_setup::gethostname_strict;
use sd_basic::id128::{Id128, sd_id128_from_string, sd_id128_get_machine};
use sd_basic::locale_util::locale_is_valid;
use sd_basic::path_util::{
    empty_or_root, filename_is_valid, path_is_absolute, path_is_valid, path_join, path_simplify,
    path_startswith,
};
use sd_basic::percent_util::uint32_scale_from_percent;
use sd_basic::rlimit_util::{RLIMIT_MAX, rlimit_from_string};
use sd_basic::sha256::parse_sha256;
use sd_basic::string_util::{URI_UNRESERVED, in_charset, strlevenshtein};
use sd_basic::time::{
    USEC_PER_MINUTE, USEC_PER_MSEC, Usec, birth_date_unset, now, parse_birth_date, usec_add,
};
use sd_basic::uid_classification::{
    uid_is_container, uid_is_dynamic, uid_is_foreign, uid_is_greeter, uid_is_system,
};
use sd_basic::user_util::{
    DEFAULT_USER_SHELL, GID_INVALID, NOBODY_USER_NAME, NOLOGIN, UID_INVALID, UID_NOBODY,
    ValidUserFlags, get_home_root, gid_is_valid, is_nologin_shell, mangle_gecos, uid_is_valid,
    valid_gecos, valid_home, valid_shell, valid_user_group_name,
};
use sd_basic::{Errno, Result, log_debug_errno, string_table};
use sd_shared::dns_domain::dns_name_is_valid;
use sd_varlink::dispatch_table;
use sd_varlink::json::{self, DispatchField, DispatchFlags, Kind, Value, VariantType};

const DEFAULT_RATELIMIT_BURST: u64 = 30;
const DEFAULT_RATELIMIT_INTERVAL_USEC: Usec = USEC_PER_MINUTE;

pub const MODE_INVALID: mode_t = mode_t::MAX;
pub const NICE_LEVEL_UNSET: i32 = i32::MAX;

pub const REBALANCE_WEIGHT_OFF: u64 = 0;
pub const REBALANCE_WEIGHT_DEFAULT: u64 = 100;
pub const REBALANCE_WEIGHT_BACKING: u64 = 20;
pub const REBALANCE_WEIGHT_MIN: u64 = 1;
pub const REBALANCE_WEIGHT_MAX: u64 = 10000;
pub const REBALANCE_WEIGHT_UNSET: u64 = u64::MAX;

pub const BLOB_DIR_MAX_SIZE: u64 = 64 * 1024 * 1024;

string_table! {
    pub enum UserDisposition {
        /// root and nobody
        Intrinsic = "intrinsic",
        /// Statically allocated for system services.
        System = "system",
        /// Dynamically allocated for system services.
        Dynamic = "dynamic",
        Regular = "regular",
        Container = "container",
        /// Of the range for foreign OS images.
        Foreign = "foreign",
        /// Above 2^31.
        Reserved = "reserved",
    }
}

string_table! {
    pub enum UserStorage {
        Classic = "classic",
        Luks = "luks",
        /// A directory with an .identity file in it, which `Classic` lacks.
        Directory = "directory",
        Subvolume = "subvolume",
        Fscrypt = "fscrypt",
        Cifs = "cifs",
    }
}

string_table! {
    pub enum AutoResizeMode {
        Off = "off",
        /// At login.
        Grow = "grow",
        /// Shrink at logout, grow at login.
        ShrinkAndGrow = "shrink-and-grow",
    }
}

string_table! {
    pub enum Pkcs11RsaPadding {
        Pkcs1V15 = "pkcs1",
        OaepSha1 = "oaep-sha1",
        OaepSha256 = "oaep-sha256",
    }
}

impl Pkcs11RsaPadding {
    pub fn to_oaep_hash(self) -> Option<&'static str> {
        match self {
            Self::Pkcs1V15 => None,
            Self::OaepSha1 => Some("SHA-1"),
            Self::OaepSha256 => Some("SHA-256"),
        }
    }
}

bitflags::bitflags! {
    /// The sections a record has.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct UserRecordMask: u32 {
        const REGULAR = 1 << 0;
        const SECRET = 1 << 1;
        const PRIVILEGED = 1 << 2;
        const PER_MACHINE = 1 << 3;
        const BINDING = 1 << 4;
        const STATUS = 1 << 5;
        const SIGNATURE = 1 << 6;
    }
}

use UserRecordMask as M;

bitflags::bitflags! {
    /// What to require, allow and strip when a record is loaded.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct UserRecordLoadFlags: u32 {
        const REQUIRE_REGULAR = M::REGULAR.bits() << 7;
        const REQUIRE_SECRET = M::SECRET.bits() << 7;
        const REQUIRE_PRIVILEGED = M::PRIVILEGED.bits() << 7;
        const REQUIRE_PER_MACHINE = M::PER_MACHINE.bits() << 7;
        const REQUIRE_BINDING = M::BINDING.bits() << 7;
        const REQUIRE_STATUS = M::STATUS.bits() << 7;
        const REQUIRE_SIGNATURE = M::SIGNATURE.bits() << 7;

        const ALLOW_REGULAR = M::REGULAR.bits() << 14;
        const ALLOW_SECRET = M::SECRET.bits() << 14;
        const ALLOW_PRIVILEGED = M::PRIVILEGED.bits() << 14;
        const ALLOW_PER_MACHINE = M::PER_MACHINE.bits() << 14;
        const ALLOW_BINDING = M::BINDING.bits() << 14;
        const ALLOW_STATUS = M::STATUS.bits() << 14;
        const ALLOW_SIGNATURE = M::SIGNATURE.bits() << 14;

        const STRIP_REGULAR = M::REGULAR.bits() << 21;
        const STRIP_SECRET = M::SECRET.bits() << 21;
        const STRIP_PRIVILEGED = M::PRIVILEGED.bits() << 21;
        const STRIP_PER_MACHINE = M::PER_MACHINE.bits() << 21;
        const STRIP_BINDING = M::BINDING.bits() << 21;
        const STRIP_STATUS = M::STATUS.bits() << 21;
        const STRIP_SIGNATURE = M::SIGNATURE.bits() << 21;

        const LOAD_FULL = Self::LOAD_REFUSE_SECRET.bits() | Self::ALLOW_SECRET.bits();
        const LOAD_REFUSE_SECRET = Self::REQUIRE_REGULAR.bits()
            | Self::ALLOW_PRIVILEGED.bits()
            | Self::ALLOW_PER_MACHINE.bits()
            | Self::ALLOW_BINDING.bits()
            | Self::ALLOW_STATUS.bits()
            | Self::ALLOW_SIGNATURE.bits();
        const LOAD_MASK_SECRET = Self::LOAD_REFUSE_SECRET.bits() | Self::STRIP_SECRET.bits();
        const EXTRACT_SECRET = Self::REQUIRE_SECRET.bits()
            | Self::STRIP_REGULAR.bits()
            | Self::STRIP_PRIVILEGED.bits()
            | Self::STRIP_PER_MACHINE.bits()
            | Self::STRIP_BINDING.bits()
            | Self::STRIP_STATUS.bits()
            | Self::STRIP_SIGNATURE.bits();
        const LOAD_SIGNABLE =
            Self::REQUIRE_REGULAR.bits() | Self::ALLOW_PRIVILEGED.bits() | Self::ALLOW_PER_MACHINE.bits();
        const EXTRACT_SIGNABLE = Self::LOAD_SIGNABLE.bits()
            | Self::STRIP_SECRET.bits()
            | Self::STRIP_BINDING.bits()
            | Self::STRIP_STATUS.bits()
            | Self::STRIP_SIGNATURE.bits();
        const LOAD_EMBEDDED = Self::LOAD_SIGNABLE.bits() | Self::ALLOW_SIGNATURE.bits();
        const EXTRACT_EMBEDDED = Self::LOAD_EMBEDDED.bits()
            | Self::STRIP_SECRET.bits()
            | Self::STRIP_BINDING.bits()
            | Self::STRIP_STATUS.bits();
        const LOAD_MASK_PRIVILEGED = Self::REQUIRE_REGULAR.bits()
            | Self::STRIP_PRIVILEGED.bits()
            | Self::ALLOW_PER_MACHINE.bits()
            | Self::ALLOW_BINDING.bits()
            | Self::ALLOW_STATUS.bits()
            | Self::ALLOW_SIGNATURE.bits();
        const EXTRACT_PRIVILEGED = Self::STRIP_REGULAR.bits()
            | Self::ALLOW_PRIVILEGED.bits()
            | Self::STRIP_PER_MACHINE.bits()
            | Self::STRIP_BINDING.bits()
            | Self::STRIP_STATUS.bits()
            | Self::STRIP_SIGNATURE.bits();

        /// Log errors beyond debug level.
        const LOG = 1 << 28;
        /// Ignore errors and load what we can.
        const PERMISSIVE = 1 << 29;
        const EMPTY_OK = 1 << 30;
    }
}

use UserRecordLoadFlags as L;

impl UserRecordLoadFlags {
    pub fn require(m: UserRecordMask) -> Self {
        Self::from_bits_truncate(m.bits() << 7)
    }

    pub fn allow(m: UserRecordMask) -> Self {
        Self::from_bits_truncate(m.bits() << 14)
    }

    pub fn strip(m: UserRecordMask) -> Self {
        Self::from_bits_truncate(m.bits() << 21)
    }

    pub fn require_mask(self) -> UserRecordMask {
        M::from_bits_truncate(self.bits() >> 7)
    }

    /// What is required is allowed.
    pub fn allow_mask(self) -> UserRecordMask {
        M::from_bits_truncate(self.bits() >> 14) | self.require_mask()
    }

    pub fn strip_mask(self) -> UserRecordMask {
        M::from_bits_truncate(self.bits() >> 21)
    }

    pub fn to_json_dispatch_flags(self) -> DispatchFlags {
        let mut flags = DispatchFlags::empty();
        flags.set(DispatchFlags::LOG, self.contains(Self::LOG));
        flags.set(DispatchFlags::PERMISSIVE, self.contains(Self::PERMISSIVE));
        flags
    }
}

/// A passphrase, encrypted with a key of a PKCS#11 token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pkcs11EncryptedKey {
    pub data: Vec<u8>,
    pub uri: Option<String>,
    /// Records without the field are old ones, from when there was only PKCS#1 v1.5.
    pub padding: Pkcs11RsaPadding,
    /// What to test the decrypted passphrase against.
    pub hashed_password: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fido2HmacCredential {
    pub id: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fido2HmacSalt {
    pub credential: Fido2HmacCredential,
    pub salt: Vec<u8>,
    /// What to test the hashed salt value against.
    pub hashed_password: Option<String>,
    pub uv: Option<bool>,
    pub up: Option<bool>,
    pub client_pin: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryKey {
    /// Always "modhex64" right now.
    pub kind: Option<String>,
    pub hashed_password: Option<String>,
}

/// Limits of a tmpfs, absolute and relative.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TmpfsLimit {
    pub limit: u64,
    pub limit_scale: u32,
    pub is_set: bool,
}

impl Default for TmpfsLimit {
    fn default() -> Self {
        Self {
            limit: u64::MAX,
            limit_scale: u32::MAX,
            is_set: false,
        }
    }
}

/// Numbers that are not set are the maximum of their type.
#[derive(Clone, Debug)]
pub struct UserRecord {
    pub mask: UserRecordMask,
    /// Parts are missing since we may not see them.
    pub incomplete: bool,

    pub user_name: Option<String>,
    pub realm: Option<String>,
    /// NAME@REALM, if there is a realm.
    pub user_name_and_realm_auto: Option<String>,
    pub aliases: Vec<String>,
    pub uuid: Id128,
    pub real_name: Option<String>,
    pub email_address: Option<String>,
    pub password_hint: Option<String>,
    pub icon_name: Option<String>,
    pub location: Option<String>,
    /// See [`sd_basic::time::birth_date_is_set`].
    pub birth_date: libc::tm,

    pub blob_directory: Option<String>,
    pub blob_manifest: IndexMap<String, [u8; 32]>,

    pub disposition: Option<UserDisposition>,
    pub last_change_usec: u64,
    pub last_password_change_usec: u64,

    pub shell: Option<String>,
    pub umask: mode_t,
    pub environment: Vec<String>,
    pub time_zone: Option<String>,
    pub preferred_language: Option<String>,
    pub additional_languages: Vec<String>,
    pub nice_level: i32,
    pub rlimits: [Option<libc::rlimit>; RLIMIT_MAX],

    pub locked: Option<bool>,
    pub not_before_usec: u64,
    pub not_after_usec: u64,

    pub storage: Option<UserStorage>,
    pub disk_size: u64,
    /// Relative to the free bytes of the medium, where `u32::MAX` is 100%.
    pub disk_size_relative: u64,
    pub skeleton_directory: Option<String>,
    pub access_mode: mode_t,
    pub auto_resize_mode: Option<AutoResizeMode>,
    pub rebalance_weight: u64,

    pub tasks_max: u64,
    pub memory_high: u64,
    pub memory_max: u64,
    pub cpu_weight: u64,
    pub io_weight: u64,

    pub nosuid: bool,
    pub nodev: bool,
    pub noexec: bool,

    pub hashed_password: Vec<String>,
    pub ssh_authorized_keys: Vec<String>,
    pub password: Vec<String>,
    pub token_pin: Vec<String>,

    pub cifs_domain: Option<String>,
    pub cifs_user_name: Option<String>,
    pub cifs_service: Option<String>,
    pub cifs_extra_mount_options: Option<String>,

    pub image_path: Option<String>,
    /// Where the image is if the record does not say so.
    pub image_path_auto: Option<String>,
    pub home_directory: Option<String>,
    /// Where the home directory is if the record does not say so.
    pub home_directory_auto: Option<String>,

    pub fallback_shell: Option<String>,
    pub fallback_home_directory: Option<String>,

    pub uid: uid_t,
    pub gid: gid_t,

    pub member_of: Vec<String>,

    pub file_system_type: Option<String>,
    pub partition_uuid: Id128,
    pub luks_uuid: Id128,
    pub file_system_uuid: Id128,

    pub luks_discard: Option<bool>,
    pub luks_offline_discard: Option<bool>,
    pub luks_cipher: Option<String>,
    pub luks_cipher_mode: Option<String>,
    pub luks_volume_key_size: u64,
    pub luks_pbkdf_hash_algorithm: Option<String>,
    pub luks_pbkdf_type: Option<String>,
    pub luks_pbkdf_force_iterations: u64,
    pub luks_pbkdf_time_cost_usec: u64,
    pub luks_pbkdf_memory_cost: u64,
    pub luks_pbkdf_parallel_threads: u64,
    pub luks_sector_size: u64,
    pub luks_extra_mount_options: Option<String>,

    pub disk_usage: u64,
    pub disk_free: u64,
    pub disk_ceiling: u64,
    pub disk_floor: u64,

    /// Use the fallback shell and home directory instead of the regular ones.
    pub use_fallback: bool,

    pub state: Option<String>,
    pub service: Option<String>,
    pub signed_locally: Option<bool>,

    pub good_authentication_counter: u64,
    pub bad_authentication_counter: u64,
    pub last_good_authentication_usec: u64,
    pub last_bad_authentication_usec: u64,

    pub ratelimit_begin_usec: u64,
    pub ratelimit_count: u64,
    pub ratelimit_interval_usec: u64,
    pub ratelimit_burst: u64,

    pub removable: Option<bool>,
    pub enforce_password_policy: Option<bool>,
    pub auto_login: Option<bool>,
    pub drop_caches: Option<bool>,

    pub preferred_session_type: Option<String>,
    pub preferred_session_launcher: Option<String>,

    /// How long to leave the service manager of the user around after logout.
    pub stop_delay_usec: u64,
    pub kill_processes: Option<bool>,

    /// These are `sp_min`, `sp_max`, `sp_warn`, `sp_inact` and `sp_lstchg` == 0 of /etc/shadow.
    pub password_change_min_usec: u64,
    pub password_change_max_usec: u64,
    pub password_change_warn_usec: u64,
    pub password_change_inactive_usec: u64,
    pub password_change_now: Option<bool>,

    pub pkcs11_token_uri: Vec<String>,
    pub pkcs11_encrypted_key: Vec<Pkcs11EncryptedKey>,
    pub pkcs11_protected_authentication_path_permitted: Option<bool>,

    pub fido2_hmac_credential: Vec<Fido2HmacCredential>,
    pub fido2_hmac_salt: Vec<Fido2HmacSalt>,
    pub fido2_user_presence_permitted: Option<bool>,
    pub fido2_user_verification_permitted: Option<bool>,

    pub recovery_key_type: Vec<String>,
    pub recovery_key: Vec<RecoveryKey>,

    pub capability_bounding_set: Vec<String>,
    pub capability_ambient_set: Vec<String>,

    pub self_modifiable_fields: Vec<String>,
    pub self_modifiable_blobs: Vec<String>,
    pub self_modifiable_privileged: Vec<String>,

    pub tmp_limit: TmpfsLimit,
    pub dev_shm_limit: TmpfsLimit,

    pub default_area: Option<String>,

    pub json: Value,
}

impl Default for UserRecord {
    fn default() -> Self {
        Self::new()
    }
}

/// Logs what is wrong with a value and returns an errno.
macro_rules! refuse {
    ($v:expr, $flags:expr, $errno:ident, $($arg:tt)*) => {{
        json::json_log!($v, $flags, $($arg)*);
        return Err(Errno::$errno);
    }};
}
pub(crate) use refuse;

pub fn json_dispatch_realm(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    s: &mut Option<String>,
) -> Result {
    json::dispatch_validated(name, v, flags, s, "a valid DNS domain", dns_name_is_valid)
}

pub fn json_dispatch_gecos(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    s: &mut Option<String>,
) -> Result {
    let n = match v.kind() {
        Kind::Null => {
            *s = None;
            return Ok(());
        }
        Kind::String(n) => n,
        _ => refuse!(v, flags, EINVAL, "JSON field '{name}' is not a string."),
    };
    *s = Some(if valid_gecos(n) {
        n.clone()
    } else {
        json::json_log!(
            v,
            flags | DispatchFlags::DEBUG,
            "JSON field '{name}' is not a valid GECOS compatible string, mangling."
        );
        mangle_gecos(n)
    });
    Ok(())
}

fn json_dispatch_nice(name: &str, v: &Value, flags: DispatchFlags, nl: &mut i32) -> Result {
    if v.is_null() {
        *nl = NICE_LEVEL_UNSET;
        return Ok(());
    }
    let Some(m) = json::integer(v) else {
        refuse!(v, flags, EINVAL, "JSON field '{name}' is not a string.");
    };
    match i32::try_from(m) {
        Ok(m) if (libc::PRIO_MIN..libc::PRIO_MAX).contains(&m) => *nl = m,
        _ => refuse!(
            v,
            flags,
            ERANGE,
            "JSON field '{name}' is not a valid nice level."
        ),
    }
    Ok(())
}

fn json_dispatch_rlimit_value(name: &str, v: &Value, flags: DispatchFlags) -> Result<libc::rlim_t> {
    if v.is_null() {
        return Ok(libc::RLIM_INFINITY);
    }
    match json::unsigned(v) {
        Some(libc::RLIM_INFINITY) => refuse!(
            v,
            flags,
            ERANGE,
            "Resource limit value '{name}' is out of range."
        ),
        Some(w) => Ok(w),
        None => refuse!(
            v,
            flags,
            EINVAL,
            "Resource limit value '{name}' is not an unsigned integer."
        ),
    }
}

fn json_dispatch_rlimits(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    limits: &mut [Option<libc::rlimit>; RLIMIT_MAX],
) -> Result {
    let object = match v.kind() {
        Kind::Null => {
            *limits = [None; RLIMIT_MAX];
            return Ok(());
        }
        Kind::Object(o) => o,
        _ => refuse!(v, flags, EINVAL, "JSON field '{name}' is not an object."),
    };
    for (key, value) in object {
        let Some(l) = key.strip_prefix("RLIMIT_").and_then(rlimit_from_string) else {
            return Err(json::json_log_errno_field!(
                v,
                flags,
                Errno::EINVAL,
                "Resource limit '{key}' not known."
            ));
        };
        let Kind::Object(limit) = value.kind() else {
            refuse!(
                value,
                flags,
                EINVAL,
                "Resource limit '{key}' has invalid value."
            );
        };
        if limit.len() != 2 {
            refuse!(
                value,
                flags,
                EINVAL,
                "Resource limit '{key}' value is does not have two fields as expected."
            );
        }
        let Some(cur) = limit.get("cur") else {
            refuse!(
                value,
                flags,
                EINVAL,
                "Resource limit '{key}' lacks 'cur' field."
            );
        };
        let rlim_cur = json_dispatch_rlimit_value("cur", cur, flags)?;
        let Some(max) = limit.get("max") else {
            refuse!(
                value,
                flags,
                EINVAL,
                "Resource limit '{key}' lacks 'max' field."
            );
        };
        let rlim_max = json_dispatch_rlimit_value("max", max, flags)?;
        limits[l as usize] = Some(libc::rlimit { rlim_cur, rlim_max });
    }
    Ok(())
}

fn json_dispatch_shell(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    s: &mut Option<String>,
) -> Result {
    json::dispatch_validated(name, v, flags, s, "a valid shell path", valid_shell)
}

fn json_dispatch_birth_date(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    ret: &mut libc::tm,
) -> Result {
    let s = match v.kind() {
        Kind::Null => {
            *ret = birth_date_unset();
            return Ok(());
        }
        Kind::String(s) => s,
        _ => refuse!(v, flags, EINVAL, "JSON field '{name}' is not a string."),
    };
    *ret = parse_birth_date(s).map_err(|e| {
        let what = "a valid ISO 8601 date (expected YYYY-MM-DD)";
        json::json_log_errno_field!(v, flags, e, "JSON field '{name}' is not {what}.")
    })?;
    Ok(())
}

fn json_dispatch_home_directory(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    s: &mut Option<String>,
) -> Result {
    json::dispatch_validated(name, v, flags, s, "a valid home directory path", valid_home)
}

fn json_dispatch_image_path(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    s: &mut Option<String>,
) -> Result {
    json::dispatch_validated(name, v, flags, s, "a valid image path", |n| {
        !empty_or_root(Some(n)) && path_is_valid(n) && path_is_absolute(n)
    })
}

fn json_dispatch_locale(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    s: &mut Option<String>,
) -> Result {
    json::dispatch_validated(name, v, flags, s, "a valid locale", locale_is_valid)
}

fn json_dispatch_locales(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    l: &mut Vec<String>,
) -> Result {
    let array = match v.kind() {
        Kind::Null => {
            l.clear();
            return Ok(());
        }
        Kind::Array(a) => a,
        _ => refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not an array of strings."
        ),
    };
    let mut n = Vec::with_capacity(array.len());
    for e in array {
        let Some(locale) = e.as_str() else {
            refuse!(
                v,
                flags,
                EINVAL,
                "JSON field '{name}' is not an array of strings."
            );
        };
        if !locale_is_valid(locale) {
            refuse!(
                v,
                flags,
                EINVAL,
                "JSON field '{name}' is not an array of valid locales."
            );
        }
        n.push(locale.to_owned());
    }
    *l = n;
    Ok(())
}

pub fn json_dispatch_user_disposition(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    d: &mut Option<UserDisposition>,
) -> Result {
    json::dispatch_enum(name, v, flags, d, UserDisposition::from_string)
}

fn json_dispatch_user_storage(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    s: &mut Option<UserStorage>,
) -> Result {
    json::dispatch_enum(name, v, flags, s, UserStorage::from_string)
}

fn json_dispatch_in_range(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    u: &mut u64,
    min: u64,
    max: u64,
) -> Result {
    if v.is_null() {
        *u = u64::MAX;
        return Ok(());
    }
    let Some(k) = json::unsigned(v) else {
        refuse!(v, flags, EINVAL, "JSON field '{name}' is not an integer.");
    };
    if !(min..=max).contains(&k) {
        let ellipsis = glyph(Glyph::Ellipsis);
        refuse!(
            v,
            flags,
            ERANGE,
            "JSON field '{name}' is not in valid range {min}{ellipsis}{max}."
        );
    }
    *u = k;
    Ok(())
}

fn json_dispatch_tasks_or_memory_max(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    limit: &mut u64,
) -> Result {
    json_dispatch_in_range(name, v, flags, limit, 1, u64::MAX - 1)
}

fn json_dispatch_weight(name: &str, v: &Value, flags: DispatchFlags, weight: &mut u64) -> Result {
    json_dispatch_in_range(name, v, flags, weight, CGROUP_WEIGHT_MIN, CGROUP_WEIGHT_MAX)
}

/// Adds to the list, without duplicates.
pub fn json_dispatch_user_group_list(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    list: &mut Vec<String>,
) -> Result {
    let Kind::Array(array) = v.kind() else {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not an array of strings."
        );
    };
    let allow = if flags.contains(DispatchFlags::RELAX) {
        ValidUserFlags::RELAX
    } else {
        ValidUserFlags::empty()
    };
    let mut l = Vec::with_capacity(array.len());
    for e in array {
        let Some(user) = e.as_str() else {
            refuse!(e, flags, EINVAL, "JSON array element is not a string.");
        };
        if !valid_user_group_name(user, allow) {
            refuse!(
                e,
                flags,
                EINVAL,
                "JSON array element is not a valid user/group name: {user}"
            );
        }
        l.push(user.to_owned());
    }
    strv_extend_strv(list, l);
    Ok(())
}

/// `strv_extend_strv()` that filters duplicates.
pub(crate) fn strv_extend_strv(list: &mut Vec<String>, l: impl IntoIterator<Item = String>) {
    for e in l {
        if !list.contains(&e) {
            list.push(e);
        }
    }
}

const SECRET_DISPATCH_TABLE: &[DispatchField<UserRecord>] = dispatch_table! { UserRecord;
    "password", _, json::dispatch_strv, password, 0;
    "tokenPin", _, json::dispatch_strv, token_pin, 0;
    // Of older records.
    "pkcs11Pin", _, json::dispatch_strv, token_pin, 0;
    "pkcs11ProtectedAuthenticationPathPermitted", VariantType::Boolean, json::dispatch_tristate, pkcs11_protected_authentication_path_permitted, 0;
    "fido2UserPresencePermitted", VariantType::Boolean, json::dispatch_tristate, fido2_user_presence_permitted, 0;
    "fido2UserVerificationPermitted", VariantType::Boolean, json::dispatch_tristate, fido2_user_verification_permitted, 0;
};

fn dispatch_secret(v: &Value, flags: DispatchFlags, h: &mut UserRecord) -> Result {
    json::dispatch_nested(v, SECRET_DISPATCH_TABLE, flags, h)
}

/// A superficial check of the syntax of RFC7512.
pub fn pkcs11_uri_valid(uri: &str) -> bool {
    uri.strip_prefix("pkcs11:").is_some_and(|p| {
        !p.is_empty()
            && p.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".~/-_?;&%=".contains(&c))
    })
}

fn dispatch_pkcs11_uri(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    s: &mut Option<String>,
) -> Result {
    json::dispatch_validated(
        name,
        v,
        flags,
        s,
        "a valid RFC7512 PKCS#11 URI",
        pkcs11_uri_valid,
    )
}

fn dispatch_pkcs11_uri_array(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    l: &mut Vec<String>,
) -> Result {
    let array = match v.kind() {
        Kind::Null => {
            l.clear();
            return Ok(());
        }
        Kind::String(n) => {
            if !pkcs11_uri_valid(n) {
                refuse!(
                    v,
                    flags,
                    EINVAL,
                    "JSON field '{name}' is not a valid RFC7512 PKCS#11 URI."
                );
            }
            *l = vec![n.clone()];
            return Ok(());
        }
        Kind::Array(a) => a,
        _ => refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not a string or array of strings."
        ),
    };
    let mut z = Vec::with_capacity(array.len());
    for e in array {
        let Some(n) = e.as_str() else {
            refuse!(e, flags, EINVAL, "JSON array element is not a string.");
        };
        if !pkcs11_uri_valid(n) {
            refuse!(
                v,
                flags,
                EINVAL,
                "JSON array element in '{name}' is not a valid RFC7512 PKCS#11 URI: {n}"
            );
        }
        z.push(n.to_owned());
    }
    *l = z;
    Ok(())
}

fn unbase64(v: &Value) -> Result<Vec<u8>> {
    v.as_str().ok_or(Errno::EINVAL).and_then(unbase64mem)
}

fn dispatch_base64(v: &Value, flags: DispatchFlags, data: &mut Vec<u8>, what: &str) -> Result {
    *data = if v.is_null() {
        Vec::new()
    } else {
        unbase64(v).map_err(|e| json::json_log_errno!(v, flags, e, "Failed to decode {what}"))?
    };
    Ok(())
}

fn dispatch_pkcs11_key_data(
    _: &str,
    v: &Value,
    flags: DispatchFlags,
    data: &mut Vec<u8>,
) -> Result {
    dispatch_base64(v, flags, data, "encrypted PKCS#11 key")
}

fn dispatch_pkcs11_padding(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    p: &mut Pkcs11RsaPadding,
) -> Result {
    let s = match v.kind() {
        Kind::Null => {
            *p = Pkcs11RsaPadding::Pkcs1V15;
            return Ok(());
        }
        Kind::String(s) => s,
        _ => refuse!(v, flags, EINVAL, "JSON field '{name}' is not a string."),
    };
    let Some(x) = Pkcs11RsaPadding::from_string(s) else {
        return Err(json::json_log_errno_field!(
            v,
            flags,
            Errno::EINVAL,
            "JSON field '{name}' has unsupported value '{s}'."
        ));
    };
    *p = x;
    Ok(())
}

/// Appends an array of objects to a list, each of them as described by `table`.
fn dispatch_objects<T>(
    name: &str,
    v: &Value,
    table: &[DispatchField<T>],
    flags: DispatchFlags,
    list: &mut Vec<T>,
    new: impl Fn() -> T,
) -> Result {
    let Kind::Array(array) = v.kind() else {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not an array of objects."
        );
    };
    for e in array {
        if !e.is_object() {
            refuse!(e, flags, EINVAL, "JSON array element is not an object.");
        }
        let mut k = new();
        json::dispatch(e, table, flags, &mut k)?;
        list.push(k);
    }
    Ok(())
}

const PKCS11_KEY_DISPATCH_TABLE: &[DispatchField<Pkcs11EncryptedKey>] = dispatch_table! { Pkcs11EncryptedKey;
    "uri", VariantType::String, dispatch_pkcs11_uri, uri, json::MANDATORY;
    "data", VariantType::String, dispatch_pkcs11_key_data, data, json::MANDATORY;
    "hashedPassword", VariantType::String, json::dispatch_string, hashed_password, json::MANDATORY;
    "padding", VariantType::String, dispatch_pkcs11_padding, padding, 0;
};

fn dispatch_pkcs11_key(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    keys: &mut Vec<Pkcs11EncryptedKey>,
) -> Result {
    dispatch_objects(name, v, PKCS11_KEY_DISPATCH_TABLE, flags, keys, || {
        Pkcs11EncryptedKey {
            data: Vec::new(),
            uri: None,
            padding: Pkcs11RsaPadding::Pkcs1V15,
            hashed_password: None,
        }
    })
}

fn dispatch_fido2_hmac_credential(
    _: &str,
    v: &Value,
    flags: DispatchFlags,
    k: &mut Fido2HmacCredential,
) -> Result {
    dispatch_base64(v, flags, &mut k.id, "FIDO2 credential ID")
}

fn dispatch_fido2_hmac_credential_array(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    list: &mut Vec<Fido2HmacCredential>,
) -> Result {
    let Kind::Array(array) = v.kind() else {
        refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not an array of strings."
        );
    };
    for e in array {
        let id = unbase64(e).map_err(|e| {
            json::json_log_errno!(v, flags, e, "Failed to decode FIDO2 credential ID")
        })?;
        list.push(Fido2HmacCredential { id });
    }
    Ok(())
}

fn dispatch_fido2_hmac_salt_value(
    _: &str,
    v: &Value,
    flags: DispatchFlags,
    salt: &mut Vec<u8>,
) -> Result {
    dispatch_base64(v, flags, salt, "FIDO2 salt")
}

const FIDO2_HMAC_SALT_DISPATCH_TABLE: &[DispatchField<Fido2HmacSalt>] = dispatch_table! { Fido2HmacSalt;
    "credential", VariantType::String, dispatch_fido2_hmac_credential, credential, json::MANDATORY;
    "salt", VariantType::String, dispatch_fido2_hmac_salt_value, salt, json::MANDATORY;
    "hashedPassword", VariantType::String, json::dispatch_string, hashed_password, json::MANDATORY;
    "up", VariantType::Boolean, json::dispatch_tristate, up, 0;
    "uv", VariantType::Boolean, json::dispatch_tristate, uv, 0;
    "clientPin", VariantType::Boolean, json::dispatch_tristate, client_pin, 0;
};

fn dispatch_fido2_hmac_salt(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    list: &mut Vec<Fido2HmacSalt>,
) -> Result {
    dispatch_objects(
        name,
        v,
        FIDO2_HMAC_SALT_DISPATCH_TABLE,
        flags,
        list,
        Fido2HmacSalt::default,
    )
}

const RECOVERY_KEY_DISPATCH_TABLE: &[DispatchField<RecoveryKey>] = dispatch_table! { RecoveryKey;
    "type", VariantType::String, json::dispatch_string, kind, json::MANDATORY;
    "hashedPassword", VariantType::String, json::dispatch_string, hashed_password, json::MANDATORY;
};

fn dispatch_recovery_key(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    list: &mut Vec<RecoveryKey>,
) -> Result {
    dispatch_objects(
        name,
        v,
        RECOVERY_KEY_DISPATCH_TABLE,
        flags,
        list,
        RecoveryKey::default,
    )
}

fn dispatch_auto_resize_mode(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    mode: &mut Option<AutoResizeMode>,
) -> Result {
    *mode = match v.kind() {
        Kind::Null => None,
        Kind::Bool(true) => Some(AutoResizeMode::ShrinkAndGrow),
        Kind::Bool(false) => Some(AutoResizeMode::Off),
        Kind::String(s) => {
            let m = AutoResizeMode::from_string(s);
            if m.is_none() {
                refuse!(
                    v,
                    flags,
                    EINVAL,
                    "JSON field '{name}' is not a valid automatic resize mode."
                );
            }
            m
        }
        _ => refuse!(
            v,
            flags,
            EINVAL,
            "JSON field '{name}' is not a string, boolean or null."
        ),
    };
    Ok(())
}

fn dispatch_rebalance_weight(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    weight: &mut u64,
) -> Result {
    *weight = match v.kind() {
        Kind::Null => REBALANCE_WEIGHT_UNSET,
        Kind::Bool(true) => REBALANCE_WEIGHT_DEFAULT,
        Kind::Bool(false) => REBALANCE_WEIGHT_OFF,
        _ => match json::unsigned(v) {
            None => refuse!(
                v,
                flags,
                EINVAL,
                "JSON field '{name}' is not an unsigned integer, boolean or null."
            ),
            Some(0) => REBALANCE_WEIGHT_OFF,
            Some(u @ REBALANCE_WEIGHT_MIN..=REBALANCE_WEIGHT_MAX) => u,
            Some(_) => {
                let ellipsis = glyph(Glyph::Ellipsis);
                refuse!(
                    v,
                    flags,
                    ERANGE,
                    "Rebalance weight is out of valid range {REBALANCE_WEIGHT_MIN}{ellipsis}{REBALANCE_WEIGHT_MAX}."
                );
            }
        },
    };
    Ok(())
}

fn dispatch_tmpfs_limit(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    limit: &mut TmpfsLimit,
) -> Result {
    if v.is_null() {
        *limit = TmpfsLimit::default();
        return Ok(());
    }
    json::dispatch_uint64(name, v, flags, &mut limit.limit)?;
    limit.is_set = true;
    Ok(())
}

fn dispatch_tmpfs_limit_scale(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    limit: &mut TmpfsLimit,
) -> Result {
    if v.is_null() {
        *limit = TmpfsLimit::default();
        return Ok(());
    }
    json::dispatch_uint32(name, v, flags, &mut limit.limit_scale)?;
    limit.is_set = true;
    Ok(())
}

const PRIVILEGED_DISPATCH_TABLE: &[DispatchField<UserRecord>] = dispatch_table! { UserRecord;
    "passwordHint", VariantType::String, json::dispatch_string, password_hint, 0;
    "hashedPassword", _, json::dispatch_strv, hashed_password, json::STRICT;
    "sshAuthorizedKeys", _, json::dispatch_strv, ssh_authorized_keys, 0;
    "pkcs11EncryptedKey", VariantType::Array, dispatch_pkcs11_key, pkcs11_encrypted_key, 0;
    "fido2HmacSalt", VariantType::Array, dispatch_fido2_hmac_salt, fido2_hmac_salt, 0;
    "recoveryKey", VariantType::Array, dispatch_recovery_key, recovery_key, 0;
};

fn dispatch_privileged(v: &Value, flags: DispatchFlags, h: &mut UserRecord) -> Result {
    json::dispatch_nested(v, PRIVILEGED_DISPATCH_TABLE, flags, h)
}

/// For the sections with an object per machine: ours, taken apart by `table`.
pub(crate) fn dispatch_for_this_machine<T>(
    name: &str,
    v: Option<&Value>,
    table: &[DispatchField<T>],
    flags: DispatchFlags,
    h: &mut T,
) -> Result {
    let Some(v) = v else { return Ok(()) };
    if !v.is_object() {
        refuse!(v, flags, EINVAL, "JSON field '{name}' is not an object.");
    }
    let mid = sd_id128_get_machine()
        .map_err(|e| json::json_log_errno!(v, flags, e, "Failed to determine machine ID"))?;
    match v.get(mid.to_string()) {
        Some(m) => json::dispatch_nested(m, table, flags, h),
        None => Ok(()),
    }
}

const BINDING_DISPATCH_TABLE: &[DispatchField<UserRecord>] = dispatch_table! { UserRecord;
    "blobDirectory", VariantType::String, json::dispatch_path, blob_directory, json::STRICT;
    "imagePath", VariantType::String, json_dispatch_image_path, image_path, 0;
    "homeDirectory", VariantType::String, json_dispatch_home_directory, home_directory, 0;
    "partitionUuid", VariantType::String, json::dispatch_id128, partition_uuid, 0;
    "luksUuid", VariantType::String, json::dispatch_id128, luks_uuid, 0;
    "fileSystemUuid", VariantType::String, json::dispatch_id128, file_system_uuid, 0;
    "uid", VariantType::Unsigned, json::dispatch_uid_gid, uid, 0;
    "gid", VariantType::Unsigned, json::dispatch_uid_gid, gid, 0;
    "storage", VariantType::String, json_dispatch_user_storage, storage, 0;
    "fileSystemType", VariantType::String, json::dispatch_string, file_system_type, json::STRICT;
    "luksCipher", VariantType::String, json::dispatch_string, luks_cipher, json::STRICT;
    "luksCipherMode", VariantType::String, json::dispatch_string, luks_cipher_mode, json::STRICT;
    "luksVolumeKeySize", _, json::dispatch_uint64, luks_volume_key_size, 0;
};

fn dispatch_blob_manifest(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    ret: &mut IndexMap<String, [u8; 32]>,
) -> Result {
    let Kind::Object(object) = v.kind() else {
        refuse!(v, flags, EINVAL, "JSON field '{name}' is not an object.");
    };
    let mut manifest = IndexMap::new();
    for (key, value) in object {
        let Some(text) = value.as_str() else {
            refuse!(value, flags, EINVAL, "Blob entry '{key}' has invalid hash.");
        };
        if !suitable_blob_filename(key) {
            refuse!(
                value,
                flags,
                EINVAL,
                "Blob entry '{key}' has invalid filename."
            );
        }
        let hash = parse_sha256(text).map_err(|e| {
            let what = "has invalid hash";
            json::json_log_errno_field!(value, flags, e, "Blob entry '{key}' {what}: {text}")
        })?;
        manifest.insert(key.clone(), hash);
    }
    *ret = manifest;
    Ok(())
}

/// Matches `ids`, a string or an array of them, with what `matches` says about each.
fn per_machine_any(
    ids: &Value,
    flags: DispatchFlags,
    what: &str,
    matches: impl Fn(&Value, &str) -> bool,
) -> bool {
    match ids.kind() {
        Kind::String(s) => matches(ids, s),
        Kind::Array(array) => array.iter().any(|e| {
            let Some(s) = e.as_str() else {
                json::json_log!(e, flags, "{what} is not a string, ignoring: Success");
                return false;
            };
            matches(e, s)
        }),
        _ => {
            json::json_log!(
                ids,
                flags,
                "{what} is not a string or array of strings, ignoring: Success"
            );
            false
        }
    }
}

pub fn per_machine_id_match(ids: &Value, flags: DispatchFlags) -> Result<bool> {
    let mid = sd_id128_get_machine()
        .map_err(|e| json::json_log_errno!(ids, flags, e, "Failed to acquire machine ID"))?;
    Ok(per_machine_any(
        ids,
        flags,
        "Machine ID",
        |v, s| match sd_id128_from_string(s) {
            Ok(k) => k == mid,
            Err(e) => {
                json::json_log_errno!(v, flags, e, "{s} is not a valid machine ID, ignoring");
                false
            }
        },
    ))
}

pub fn per_machine_hostname_match(hns: &Value, flags: DispatchFlags) -> Result<bool> {
    let hn = match gethostname_strict() {
        Ok(hn) => hn,
        Err(e @ Errno::ENXIO) => {
            let what = "No hostname set, not matching perMachine hostname record";
            json::json_log_errno!(hns, flags, e, "{what}");
            return Ok(false);
        }
        Err(e) => {
            return Err(json::json_log_errno!(
                hns,
                flags,
                e,
                "Failed to acquire hostname"
            ));
        }
    };
    Ok(per_machine_any(hns, flags, "Hostname", |_, s| s == hn))
}

/// Whether an entry of a `perMachine` array is for this machine.
pub fn per_machine_match(entry: &Value, flags: DispatchFlags) -> Result<bool> {
    if let Some(m) = entry.get("matchMachineId")
        && per_machine_id_match(m, flags)?
    {
        return Ok(true);
    }
    if let Some(m) = entry.get("matchNotMachineId")
        && !per_machine_id_match(m, flags)?
    {
        return Ok(true);
    }
    if let Some(m) = entry.get("matchHostname")
        && per_machine_hostname_match(m, flags)?
    {
        return Ok(true);
    }
    if let Some(m) = entry.get("matchNotHostname")
        && !per_machine_hostname_match(m, flags)?
    {
        return Ok(true);
    }
    Ok(false)
}

const PER_MACHINE_DISPATCH_TABLE: &[DispatchField<UserRecord>] = dispatch_table! { UserRecord;
    "matchMachineId", _;
    "matchNotMachineId", _;
    "matchHostname", _;
    "matchNotHostname", _;
    "blobDirectory", VariantType::String, json::dispatch_path, blob_directory, json::STRICT;
    "blobManifest", VariantType::Object, dispatch_blob_manifest, blob_manifest, 0;
    "iconName", VariantType::String, json::dispatch_string, icon_name, json::STRICT;
    "location", VariantType::String, json::dispatch_string, location, 0;
    "shell", VariantType::String, json_dispatch_shell, shell, 0;
    "umask", _, json::dispatch_access_mode, umask, json::STRICT;
    "environment", VariantType::Array, json::dispatch_strv_environment, environment, 0;
    "timeZone", VariantType::String, json::dispatch_string, time_zone, json::STRICT;
    "preferredLanguage", VariantType::String, json_dispatch_locale, preferred_language, 0;
    "additionalLanguages", VariantType::Array, json_dispatch_locales, additional_languages, 0;
    "niceLevel", _, json_dispatch_nice, nice_level, 0;
    "resourceLimits", _, json_dispatch_rlimits, rlimits, 0;
    "locked", VariantType::Boolean, json::dispatch_tristate, locked, 0;
    "notBeforeUSec", _, json::dispatch_uint64, not_before_usec, 0;
    "notAfterUSec", _, json::dispatch_uint64, not_after_usec, 0;
    "storage", VariantType::String, json_dispatch_user_storage, storage, 0;
    "diskSize", _, json::dispatch_uint64, disk_size, 0;
    "diskSizeRelative", _, json::dispatch_uint64, disk_size_relative, 0;
    "skeletonDirectory", VariantType::String, json::dispatch_path, skeleton_directory, json::STRICT;
    "accessMode", _, json::dispatch_access_mode, access_mode, 0;
    "tasksMax", VariantType::Unsigned, json_dispatch_tasks_or_memory_max, tasks_max, 0;
    "memoryHigh", VariantType::Unsigned, json_dispatch_tasks_or_memory_max, memory_high, 0;
    "memoryMax", VariantType::Unsigned, json_dispatch_tasks_or_memory_max, memory_max, 0;
    "cpuWeight", VariantType::Unsigned, json_dispatch_weight, cpu_weight, 0;
    "ioWeight", VariantType::Unsigned, json_dispatch_weight, io_weight, 0;
    "mountNoDevices", VariantType::Boolean, json::dispatch_bool, nodev, 0;
    "mountNoSuid", VariantType::Boolean, json::dispatch_bool, nosuid, 0;
    "mountNoExecute", VariantType::Boolean, json::dispatch_bool, noexec, 0;
    "cifsDomain", VariantType::String, json::dispatch_string, cifs_domain, json::STRICT;
    "cifsUserName", VariantType::String, json::dispatch_string, cifs_user_name, json::STRICT;
    "cifsService", VariantType::String, json::dispatch_string, cifs_service, json::STRICT;
    "cifsExtraMountOptions", VariantType::String, json::dispatch_string, cifs_extra_mount_options, 0;
    "imagePath", VariantType::String, json::dispatch_path, image_path, json::STRICT;
    "uid", VariantType::Unsigned, json::dispatch_uid_gid, uid, 0;
    "gid", VariantType::Unsigned, json::dispatch_uid_gid, gid, 0;
    "memberOf", VariantType::Array, json_dispatch_user_group_list, member_of, json::RELAX;
    "capabilityBoundingSet", VariantType::Array, json::dispatch_strv, capability_bounding_set, json::STRICT;
    "capabilityAmbientSet", VariantType::Array, json::dispatch_strv, capability_ambient_set, json::STRICT;
    "fileSystemType", VariantType::String, json::dispatch_string, file_system_type, json::STRICT;
    "partitionUuid", VariantType::String, json::dispatch_id128, partition_uuid, 0;
    "luksUuid", VariantType::String, json::dispatch_id128, luks_uuid, 0;
    "fileSystemUuid", VariantType::String, json::dispatch_id128, file_system_uuid, 0;
    "luksDiscard", _, json::dispatch_tristate, luks_discard, 0;
    "luksOfflineDiscard", _, json::dispatch_tristate, luks_offline_discard, 0;
    "luksCipher", VariantType::String, json::dispatch_string, luks_cipher, json::STRICT;
    "luksCipherMode", VariantType::String, json::dispatch_string, luks_cipher_mode, json::STRICT;
    "luksVolumeKeySize", _, json::dispatch_uint64, luks_volume_key_size, 0;
    "luksPbkdfHashAlgorithm", VariantType::String, json::dispatch_string, luks_pbkdf_hash_algorithm, json::STRICT;
    "luksPbkdfType", VariantType::String, json::dispatch_string, luks_pbkdf_type, json::STRICT;
    "luksPbkdfForceIterations", _, json::dispatch_uint64, luks_pbkdf_force_iterations, 0;
    "luksPbkdfTimeCostUSec", _, json::dispatch_uint64, luks_pbkdf_time_cost_usec, 0;
    "luksPbkdfMemoryCost", _, json::dispatch_uint64, luks_pbkdf_memory_cost, 0;
    "luksPbkdfParallelThreads", _, json::dispatch_uint64, luks_pbkdf_parallel_threads, 0;
    "luksSectorSize", _, json::dispatch_uint64, luks_sector_size, 0;
    "luksExtraMountOptions", VariantType::String, json::dispatch_string, luks_extra_mount_options, 0;
    "dropCaches", VariantType::Boolean, json::dispatch_tristate, drop_caches, 0;
    "autoResizeMode", _, dispatch_auto_resize_mode, auto_resize_mode, 0;
    "rebalanceWeight", _, dispatch_rebalance_weight, rebalance_weight, 0;
    "rateLimitIntervalUSec", _, json::dispatch_uint64, ratelimit_interval_usec, 0;
    "rateLimitBurst", _, json::dispatch_uint64, ratelimit_burst, 0;
    "enforcePasswordPolicy", VariantType::Boolean, json::dispatch_tristate, enforce_password_policy, 0;
    "autoLogin", VariantType::Boolean, json::dispatch_tristate, auto_login, 0;
    "preferredSessionType", VariantType::String, json::dispatch_string, preferred_session_type, json::STRICT;
    "preferredSessionLauncher", VariantType::String, json::dispatch_string, preferred_session_launcher, json::STRICT;
    "stopDelayUSec", _, json::dispatch_uint64, stop_delay_usec, 0;
    "killProcesses", VariantType::Boolean, json::dispatch_tristate, kill_processes, 0;
    "passwordChangeMinUSec", _, json::dispatch_uint64, password_change_min_usec, 0;
    "passwordChangeMaxUSec", _, json::dispatch_uint64, password_change_max_usec, 0;
    "passwordChangeWarnUSec", _, json::dispatch_uint64, password_change_warn_usec, 0;
    "passwordChangeInactiveUSec", _, json::dispatch_uint64, password_change_inactive_usec, 0;
    "passwordChangeNow", VariantType::Boolean, json::dispatch_tristate, password_change_now, 0;
    "pkcs11TokenUri", VariantType::Array, dispatch_pkcs11_uri_array, pkcs11_token_uri, 0;
    "fido2HmacCredential", VariantType::Array, dispatch_fido2_hmac_credential_array, fido2_hmac_credential, 0;
    "selfModifiableFields", VariantType::Array, json::dispatch_strv, self_modifiable_fields, json::STRICT;
    "selfModifiableBlobs", VariantType::Array, json::dispatch_strv, self_modifiable_blobs, json::STRICT;
    "selfModifiablePrivileged", VariantType::Array, json::dispatch_strv, self_modifiable_privileged, json::STRICT;
    "tmpLimit", _, dispatch_tmpfs_limit, tmp_limit, 0;
    "tmpLimitScale", _, dispatch_tmpfs_limit_scale, tmp_limit, 0;
    "devShmLimit", _, dispatch_tmpfs_limit, dev_shm_limit, 0;
    "devShmLimitScale", _, dispatch_tmpfs_limit_scale, dev_shm_limit, 0;
    "defaultArea", VariantType::String, json::dispatch_filename, default_area, 0;
};

pub(crate) fn dispatch_per_machine<T>(
    v: Option<&Value>,
    table: &[DispatchField<T>],
    flags: DispatchFlags,
    h: &mut T,
) -> Result {
    let Some(v) = v else { return Ok(()) };
    let Kind::Array(array) = v.kind() else {
        refuse!(v, flags, EINVAL, "JSON field 'perMachine' is not an array.");
    };
    for e in array {
        if !e.is_object() {
            refuse!(
                v,
                flags,
                EINVAL,
                "JSON field 'perMachine' is not an array of objects."
            );
        }
        if per_machine_match(e, flags)? {
            json::dispatch(e, table, flags, h)?;
        }
    }
    Ok(())
}

const STATUS_DISPATCH_TABLE: &[DispatchField<UserRecord>] = dispatch_table! { UserRecord;
    "diskUsage", _, json::dispatch_uint64, disk_usage, 0;
    "diskFree", _, json::dispatch_uint64, disk_free, 0;
    "diskSize", _, json::dispatch_uint64, disk_size, 0;
    "diskCeiling", _, json::dispatch_uint64, disk_ceiling, 0;
    "diskFloor", _, json::dispatch_uint64, disk_floor, 0;
    "state", VariantType::String, json::dispatch_string, state, json::STRICT;
    "service", VariantType::String, json::dispatch_string, service, json::STRICT;
    "signedLocally", _, json::dispatch_tristate, signed_locally, 0;
    "goodAuthenticationCounter", _, json::dispatch_uint64, good_authentication_counter, 0;
    "badAuthenticationCounter", _, json::dispatch_uint64, bad_authentication_counter, 0;
    "lastGoodAuthenticationUSec", _, json::dispatch_uint64, last_good_authentication_usec, 0;
    "lastBadAuthenticationUSec", _, json::dispatch_uint64, last_bad_authentication_usec, 0;
    "rateLimitBeginUSec", _, json::dispatch_uint64, ratelimit_begin_usec, 0;
    "rateLimitCount", _, json::dispatch_uint64, ratelimit_count, 0;
    "removable", VariantType::Boolean, json::dispatch_tristate, removable, 0;
    "accessMode", _, json::dispatch_access_mode, access_mode, 0;
    "fileSystemType", VariantType::String, json::dispatch_string, file_system_type, json::STRICT;
    "fallbackShell", VariantType::String, json_dispatch_shell, fallback_shell, 0;
    "fallbackHomeDirectory", VariantType::String, json_dispatch_home_directory, fallback_home_directory, 0;
    "useFallback", VariantType::Boolean, json::dispatch_bool, use_fallback, 0;
    "defaultArea", VariantType::String, json::dispatch_filename, default_area, 0;
    "aliases", VariantType::Array, json_dispatch_user_group_list, aliases, json::RELAX;
};

const USER_DISPATCH_TABLE: &[DispatchField<UserRecord>] = dispatch_table! { UserRecord;
    "userName", VariantType::String, json::dispatch_user_group_name, user_name, json::RELAX;
    "aliases", VariantType::Array, json_dispatch_user_group_list, aliases, json::RELAX;
    "realm", VariantType::String, json_dispatch_realm, realm, 0;
    "uuid", VariantType::String, json::dispatch_id128, uuid, 0;
    "blobDirectory", VariantType::String, json::dispatch_path, blob_directory, json::STRICT;
    "blobManifest", VariantType::Object, dispatch_blob_manifest, blob_manifest, 0;
    "realName", VariantType::String, json_dispatch_gecos, real_name, 0;
    "emailAddress", VariantType::String, json::dispatch_string, email_address, json::STRICT;
    "iconName", VariantType::String, json::dispatch_string, icon_name, json::STRICT;
    "location", VariantType::String, json::dispatch_string, location, 0;
    "birthDate", VariantType::String, json_dispatch_birth_date, birth_date, 0;
    "disposition", VariantType::String, json_dispatch_user_disposition, disposition, 0;
    "lastChangeUSec", _, json::dispatch_uint64, last_change_usec, 0;
    "lastPasswordChangeUSec", _, json::dispatch_uint64, last_password_change_usec, 0;
    "shell", VariantType::String, json_dispatch_shell, shell, 0;
    "umask", _, json::dispatch_access_mode, umask, json::STRICT;
    "environment", VariantType::Array, json::dispatch_strv_environment, environment, 0;
    "timeZone", VariantType::String, json::dispatch_string, time_zone, json::STRICT;
    "preferredLanguage", VariantType::String, json_dispatch_locale, preferred_language, 0;
    "additionalLanguages", VariantType::Array, json_dispatch_locales, additional_languages, 0;
    "niceLevel", _, json_dispatch_nice, nice_level, 0;
    "resourceLimits", _, json_dispatch_rlimits, rlimits, 0;
    "locked", VariantType::Boolean, json::dispatch_tristate, locked, 0;
    "notBeforeUSec", _, json::dispatch_uint64, not_before_usec, 0;
    "notAfterUSec", _, json::dispatch_uint64, not_after_usec, 0;
    "storage", VariantType::String, json_dispatch_user_storage, storage, 0;
    "diskSize", _, json::dispatch_uint64, disk_size, 0;
    "diskSizeRelative", _, json::dispatch_uint64, disk_size_relative, 0;
    "skeletonDirectory", VariantType::String, json::dispatch_path, skeleton_directory, json::STRICT;
    "accessMode", _, json::dispatch_access_mode, access_mode, 0;
    "tasksMax", VariantType::Unsigned, json_dispatch_tasks_or_memory_max, tasks_max, 0;
    "memoryHigh", VariantType::Unsigned, json_dispatch_tasks_or_memory_max, memory_high, 0;
    "memoryMax", VariantType::Unsigned, json_dispatch_tasks_or_memory_max, memory_max, 0;
    "cpuWeight", VariantType::Unsigned, json_dispatch_weight, cpu_weight, 0;
    "ioWeight", VariantType::Unsigned, json_dispatch_weight, io_weight, 0;
    "mountNoDevices", VariantType::Boolean, json::dispatch_bool, nodev, 0;
    "mountNoSuid", VariantType::Boolean, json::dispatch_bool, nosuid, 0;
    "mountNoExecute", VariantType::Boolean, json::dispatch_bool, noexec, 0;
    "cifsDomain", VariantType::String, json::dispatch_string, cifs_domain, json::STRICT;
    "cifsUserName", VariantType::String, json::dispatch_string, cifs_user_name, json::STRICT;
    "cifsService", VariantType::String, json::dispatch_string, cifs_service, json::STRICT;
    "cifsExtraMountOptions", VariantType::String, json::dispatch_string, cifs_extra_mount_options, 0;
    "imagePath", VariantType::String, json::dispatch_path, image_path, json::STRICT;
    "homeDirectory", VariantType::String, json_dispatch_home_directory, home_directory, 0;
    "uid", VariantType::Unsigned, json::dispatch_uid_gid, uid, 0;
    "gid", VariantType::Unsigned, json::dispatch_uid_gid, gid, 0;
    "memberOf", VariantType::Array, json_dispatch_user_group_list, member_of, json::RELAX;
    "capabilityBoundingSet", VariantType::Array, json::dispatch_strv, capability_bounding_set, json::STRICT;
    "capabilityAmbientSet", VariantType::Array, json::dispatch_strv, capability_ambient_set, json::STRICT;
    "fileSystemType", VariantType::String, json::dispatch_string, file_system_type, json::STRICT;
    "partitionUuid", VariantType::String, json::dispatch_id128, partition_uuid, 0;
    "luksUuid", VariantType::String, json::dispatch_id128, luks_uuid, 0;
    "fileSystemUuid", VariantType::String, json::dispatch_id128, file_system_uuid, 0;
    "luksDiscard", _, json::dispatch_tristate, luks_discard, 0;
    "luksOfflineDiscard", _, json::dispatch_tristate, luks_offline_discard, 0;
    "luksCipher", VariantType::String, json::dispatch_string, luks_cipher, json::STRICT;
    "luksCipherMode", VariantType::String, json::dispatch_string, luks_cipher_mode, json::STRICT;
    "luksVolumeKeySize", _, json::dispatch_uint64, luks_volume_key_size, 0;
    "luksPbkdfHashAlgorithm", VariantType::String, json::dispatch_string, luks_pbkdf_hash_algorithm, json::STRICT;
    "luksPbkdfType", VariantType::String, json::dispatch_string, luks_pbkdf_type, json::STRICT;
    "luksPbkdfForceIterations", _, json::dispatch_uint64, luks_pbkdf_force_iterations, 0;
    "luksPbkdfTimeCostUSec", _, json::dispatch_uint64, luks_pbkdf_time_cost_usec, 0;
    "luksPbkdfMemoryCost", _, json::dispatch_uint64, luks_pbkdf_memory_cost, 0;
    "luksPbkdfParallelThreads", _, json::dispatch_uint64, luks_pbkdf_parallel_threads, 0;
    "luksSectorSize", _, json::dispatch_uint64, luks_sector_size, 0;
    "luksExtraMountOptions", VariantType::String, json::dispatch_string, luks_extra_mount_options, 0;
    "dropCaches", VariantType::Boolean, json::dispatch_tristate, drop_caches, 0;
    "autoResizeMode", _, dispatch_auto_resize_mode, auto_resize_mode, 0;
    "rebalanceWeight", _, dispatch_rebalance_weight, rebalance_weight, 0;
    "service", VariantType::String, json::dispatch_string, service, json::STRICT;
    "rateLimitIntervalUSec", _, json::dispatch_uint64, ratelimit_interval_usec, 0;
    "rateLimitBurst", _, json::dispatch_uint64, ratelimit_burst, 0;
    "enforcePasswordPolicy", VariantType::Boolean, json::dispatch_tristate, enforce_password_policy, 0;
    "autoLogin", VariantType::Boolean, json::dispatch_tristate, auto_login, 0;
    "preferredSessionType", VariantType::String, json::dispatch_string, preferred_session_type, json::STRICT;
    "preferredSessionLauncher", VariantType::String, json::dispatch_string, preferred_session_launcher, json::STRICT;
    "stopDelayUSec", _, json::dispatch_uint64, stop_delay_usec, 0;
    "killProcesses", VariantType::Boolean, json::dispatch_tristate, kill_processes, 0;
    "passwordChangeMinUSec", _, json::dispatch_uint64, password_change_min_usec, 0;
    "passwordChangeMaxUSec", _, json::dispatch_uint64, password_change_max_usec, 0;
    "passwordChangeWarnUSec", _, json::dispatch_uint64, password_change_warn_usec, 0;
    "passwordChangeInactiveUSec", _, json::dispatch_uint64, password_change_inactive_usec, 0;
    "passwordChangeNow", VariantType::Boolean, json::dispatch_tristate, password_change_now, 0;
    "pkcs11TokenUri", VariantType::Array, dispatch_pkcs11_uri_array, pkcs11_token_uri, 0;
    "fido2HmacCredential", VariantType::Array, dispatch_fido2_hmac_credential_array, fido2_hmac_credential, 0;
    "recoveryKeyType", VariantType::Array, json::dispatch_strv, recovery_key_type, 0;
    "selfModifiableFields", VariantType::Array, json::dispatch_strv, self_modifiable_fields, json::STRICT;
    "selfModifiableBlobs", VariantType::Array, json::dispatch_strv, self_modifiable_blobs, json::STRICT;
    "selfModifiablePrivileged", VariantType::Array, json::dispatch_strv, self_modifiable_privileged, json::STRICT;
    "tmpLimit", _, dispatch_tmpfs_limit, tmp_limit, 0;
    "tmpLimitScale", _, dispatch_tmpfs_limit_scale, tmp_limit, 0;
    "devShmLimit", _, dispatch_tmpfs_limit, dev_shm_limit, 0;
    "devShmLimitScale", _, dispatch_tmpfs_limit_scale, dev_shm_limit, 0;
    "defaultArea", VariantType::String, json::dispatch_filename, default_area, 0;
    "perMachine", VariantType::Array;
    "binding", VariantType::Object;
    "status", VariantType::Object;
    "signature", VariantType::Array;

    // These come later, `perMachine`, `binding` and `status` since they override what is above.
    "secret", VariantType::Object;
    "privileged", VariantType::Object;
    "perMachine", VariantType::Array;
    "binding", VariantType::Object;
    "status", VariantType::Object;
    // Whoever cares about the signature asks for it.
    "signature", VariantType::Array;
};

/// Where the image of a home directory is by default. `None` for storage without an image.
pub fn user_record_build_image_path(
    storage: UserStorage,
    user_name_and_realm: &str,
) -> Option<String> {
    let suffix = match storage {
        UserStorage::Luks => ".home",
        UserStorage::Directory | UserStorage::Subvolume | UserStorage::Fscrypt => ".homedir",
        UserStorage::Classic | UserStorage::Cifs => return None,
    };
    Some(path_simplify(&format!(
        "{}/{user_name_and_realm}{suffix}",
        get_home_root()
    )))
}

const MASK_FIELD: [(UserRecordMask, &str); 6] = [
    (M::PRIVILEGED, "privileged"),
    (M::SECRET, "secret"),
    (M::BINDING, "binding"),
    (M::PER_MACHINE, "perMachine"),
    (M::STATUS, "status"),
    (M::SIGNATURE, "signature"),
];

/// Checks which sections a user or group record has, and strips those that are not wanted.
///
/// `Value` cannot mark parts as sensitive: whoever logs a record has to leave out "secret",
/// "realName", "location", "emailAddress" and "birthDate" with [`json::format_censored`].
pub fn user_group_record_mangle(
    v: &Value,
    load_flags: UserRecordLoadFlags,
) -> Result<(Value, UserRecordMask)> {
    let json_flags = load_flags.to_json_dispatch_flags();

    let Kind::Object(object) = v.kind() else {
        refuse!(
            v,
            json_flags,
            EBADMSG,
            "Record is not a JSON object, refusing."
        );
    };
    if load_flags.allow_mask().is_empty() {
        refuse!(
            v,
            json_flags,
            EINVAL,
            "Nothing allowed in record, refusing."
        );
    }
    if load_flags.strip_mask() == M::all() {
        refuse!(
            v,
            json_flags,
            EINVAL,
            "Stripping everything from record, refusing."
        );
    }

    let mut m = M::empty();
    let mut strip = Vec::new();
    let mut retain = json::Map::new();
    for (mask, name) in MASK_FIELD {
        if load_flags.strip_mask().contains(mask) {
            strip.push(name);
            continue;
        }
        if let Some(e) = object.get(name) {
            if !load_flags.allow_mask().contains(mask) {
                refuse!(
                    e,
                    json_flags,
                    EBADMSG,
                    "Record contains '{name}' field, which is not allowed."
                );
            }
            if load_flags.contains(L::STRIP_REGULAR) {
                retain.insert(name.to_owned(), e.clone());
            }
            m |= mask;
        } else if load_flags.require_mask().contains(mask) {
            refuse!(
                v,
                json_flags,
                EBADMSG,
                "Record lacks '{name}' field, which is required."
            );
        }
    }

    let w = if load_flags.contains(L::STRIP_REGULAR) {
        Value::from(retain)
    } else {
        if let Some(f) = object
            .keys()
            .find(|f| MASK_FIELD.iter().all(|(_, name)| name != f))
        {
            if !load_flags.intersects(L::ALLOW_REGULAR | L::REQUIRE_REGULAR) {
                refuse!(
                    v,
                    json_flags,
                    EBADMSG,
                    "Record contains '{f}' field, which is not allowed."
                );
            }
            m |= M::REGULAR;
        }
        let mut w = v.clone();
        json::filter(&mut w, &strip)?;
        w
    };

    if load_flags.contains(L::REQUIRE_REGULAR) && !m.contains(M::REGULAR) {
        refuse!(
            v,
            json_flags,
            EBADMSG,
            "Record lacks basic identity fields, which are required."
        );
    }
    if !load_flags.contains(L::EMPTY_OK) && m.is_empty() {
        refuse!(v, json_flags, EBADMSG, "Record is empty.");
    }
    Ok((w, m))
}

/// What a regular user may change about themselves, unless the record has a list of its own. These
/// are settings that give no unfair advantage over other users of the system.
const DEFAULT_SELF_MODIFIABLE_FIELDS: &[&str] = &[
    "realName",
    "emailAddress",
    "iconName",
    "location",
    "shell",
    "umask",
    "environment",
    "timeZone",
    "preferredLanguage",
    "additionalLanguages",
    "preferredSessionLauncher",
    "preferredSessionType",
    "defaultArea",
    "pkcs11TokenUri",
    "fido2HmacCredential",
    "recoveryKeyType",
    // Necessary to be able to change the record or the authentication methods at all.
    "lastChangeUSec",
    "lastPasswordChangeUSec",
];

const DEFAULT_SELF_MODIFIABLE_BLOBS: &[&str] = &["avatar", "login-background"];

const DEFAULT_SELF_MODIFIABLE_PRIVILEGED: &[&str] = &[
    "passwordHint",
    "hashedPassword",
    "pkcs11EncryptedKey",
    "fido2HmacSalt",
    "recoveryKey",
    "sshAuthorizedKeys",
];

impl UserRecord {
    pub fn new() -> Self {
        Self {
            mask: M::empty(),
            incomplete: false,
            user_name: None,
            realm: None,
            user_name_and_realm_auto: None,
            aliases: Vec::new(),
            uuid: Id128::NULL,
            real_name: None,
            email_address: None,
            password_hint: None,
            icon_name: None,
            location: None,
            birth_date: birth_date_unset(),
            blob_directory: None,
            blob_manifest: IndexMap::new(),
            disposition: None,
            last_change_usec: u64::MAX,
            last_password_change_usec: u64::MAX,
            shell: None,
            umask: MODE_INVALID,
            environment: Vec::new(),
            time_zone: None,
            preferred_language: None,
            additional_languages: Vec::new(),
            nice_level: NICE_LEVEL_UNSET,
            rlimits: [None; RLIMIT_MAX],
            locked: None,
            not_before_usec: u64::MAX,
            not_after_usec: u64::MAX,
            storage: None,
            disk_size: u64::MAX,
            disk_size_relative: u64::MAX,
            skeleton_directory: None,
            access_mode: MODE_INVALID,
            auto_resize_mode: None,
            rebalance_weight: REBALANCE_WEIGHT_UNSET,
            tasks_max: u64::MAX,
            memory_high: u64::MAX,
            memory_max: u64::MAX,
            cpu_weight: u64::MAX,
            io_weight: u64::MAX,
            nosuid: true,
            nodev: true,
            noexec: false,
            hashed_password: Vec::new(),
            ssh_authorized_keys: Vec::new(),
            password: Vec::new(),
            token_pin: Vec::new(),
            cifs_domain: None,
            cifs_user_name: None,
            cifs_service: None,
            cifs_extra_mount_options: None,
            image_path: None,
            image_path_auto: None,
            home_directory: None,
            home_directory_auto: None,
            fallback_shell: None,
            fallback_home_directory: None,
            uid: UID_INVALID,
            gid: GID_INVALID,
            member_of: Vec::new(),
            file_system_type: None,
            partition_uuid: Id128::NULL,
            luks_uuid: Id128::NULL,
            file_system_uuid: Id128::NULL,
            luks_discard: None,
            luks_offline_discard: None,
            luks_cipher: None,
            luks_cipher_mode: None,
            luks_volume_key_size: u64::MAX,
            luks_pbkdf_hash_algorithm: None,
            luks_pbkdf_type: None,
            luks_pbkdf_force_iterations: u64::MAX,
            luks_pbkdf_time_cost_usec: u64::MAX,
            luks_pbkdf_memory_cost: u64::MAX,
            luks_pbkdf_parallel_threads: u64::MAX,
            luks_sector_size: u64::MAX,
            luks_extra_mount_options: None,
            disk_usage: u64::MAX,
            disk_free: u64::MAX,
            disk_ceiling: u64::MAX,
            disk_floor: u64::MAX,
            use_fallback: false,
            state: None,
            service: None,
            signed_locally: None,
            good_authentication_counter: u64::MAX,
            bad_authentication_counter: u64::MAX,
            last_good_authentication_usec: u64::MAX,
            last_bad_authentication_usec: u64::MAX,
            ratelimit_begin_usec: u64::MAX,
            ratelimit_count: u64::MAX,
            ratelimit_interval_usec: u64::MAX,
            ratelimit_burst: u64::MAX,
            removable: None,
            enforce_password_policy: None,
            auto_login: None,
            drop_caches: None,
            preferred_session_type: None,
            preferred_session_launcher: None,
            stop_delay_usec: u64::MAX,
            kill_processes: None,
            password_change_min_usec: u64::MAX,
            password_change_max_usec: u64::MAX,
            password_change_warn_usec: u64::MAX,
            password_change_inactive_usec: u64::MAX,
            password_change_now: None,
            pkcs11_token_uri: Vec::new(),
            pkcs11_encrypted_key: Vec::new(),
            pkcs11_protected_authentication_path_permitted: None,
            fido2_hmac_credential: Vec::new(),
            fido2_hmac_salt: Vec::new(),
            fido2_user_presence_permitted: None,
            fido2_user_verification_permitted: None,
            recovery_key_type: Vec::new(),
            recovery_key: Vec::new(),
            capability_bounding_set: Vec::new(),
            capability_ambient_set: Vec::new(),
            self_modifiable_fields: Vec::new(),
            self_modifiable_blobs: Vec::new(),
            self_modifiable_privileged: Vec::new(),
            tmp_limit: TmpfsLimit::default(),
            dev_shm_limit: TmpfsLimit::default(),
            default_area: None,
            json: Value::NULL,
        }
    }

    /// `user_record_load()`
    pub fn load(v: &Value, load_flags: UserRecordLoadFlags) -> Result<Self> {
        let json_flags = load_flags.to_json_dispatch_flags();
        let mut h = Self::new();
        let (json, mask) = user_group_record_mangle(v, load_flags)?;
        h.mask = mask;

        json::dispatch(
            &json,
            USER_DISPATCH_TABLE,
            json_flags | DispatchFlags::ALLOW_EXTENSIONS,
            &mut h,
        )?;
        if let Some(secret) = json.get("secret").filter(|s| s.is_object()) {
            dispatch_secret(secret, json_flags | DispatchFlags::ALLOW_EXTENSIONS, &mut h)?;
        }
        if let Some(privileged) = json.get("privileged").filter(|p| p.is_object()) {
            dispatch_privileged(
                privileged,
                json_flags | DispatchFlags::ALLOW_EXTENSIONS,
                &mut h,
            )?;
        }
        dispatch_per_machine(
            json.get("perMachine"),
            PER_MACHINE_DISPATCH_TABLE,
            json_flags,
            &mut h,
        )?;
        dispatch_for_this_machine(
            "binding",
            json.get("binding"),
            BINDING_DISPATCH_TABLE,
            json_flags,
            &mut h,
        )?;
        dispatch_for_this_machine(
            "status",
            json.get("status"),
            STATUS_DISPATCH_TABLE,
            json_flags,
            &mut h,
        )?;

        h.json = json;
        if h.mask.contains(M::REGULAR) && h.user_name.is_none() {
            refuse!(
                &h.json,
                json_flags,
                EINVAL,
                "User name field missing, refusing."
            );
        }
        h.augment();
        Ok(h)
    }

    /// `user_record_build()`
    pub fn build(v: impl Into<Value>) -> Result<Self> {
        Self::load(&v.into(), L::LOAD_FULL)
    }

    /// `user_record_clone()`: what `flags` leave of the record.
    pub fn clone_with(&self, flags: UserRecordLoadFlags) -> Result<Self> {
        Self::load(&self.json, flags)
    }

    fn augment(&mut self) {
        if !self.mask.contains(M::REGULAR) {
            return;
        }
        let Some(user_name) = self.user_name.clone() else {
            return;
        };

        if let Some(realm) = &self.realm
            && self.user_name_and_realm_auto.is_none()
        {
            self.user_name_and_realm_auto = Some(format!("{user_name}@{realm}"));
        }

        // The rest makes no sense for any other users.
        if self.disposition() != Some(UserDisposition::Regular) {
            return;
        }
        if self.home_directory.is_none() && self.home_directory_auto.is_none() {
            self.home_directory_auto = Some(path_join(&[&get_home_root(), &user_name]));
        }
        if self.image_path.is_none() && self.image_path_auto.is_none() {
            let name = self.user_name_and_realm().unwrap_or(&user_name).to_owned();
            self.image_path_auto = user_record_build_image_path(self.storage(), &name);
        }
    }

    /// The name with the realm, if there is one.
    pub fn user_name_and_realm(&self) -> Option<&str> {
        self.user_name_and_realm_auto
            .as_deref()
            .or(self.user_name.as_deref())
    }

    pub fn storage(&self) -> UserStorage {
        self.storage.unwrap_or(UserStorage::Classic)
    }

    pub fn file_system_type(&self) -> &str {
        self.file_system_type.as_deref().unwrap_or("btrfs")
    }

    pub fn skeleton_directory(&self) -> &str {
        self.skeleton_directory.as_deref().unwrap_or("/etc/skel")
    }

    pub fn access_mode(&self) -> mode_t {
        if self.access_mode == MODE_INVALID {
            0o700
        } else {
            self.access_mode
        }
    }

    fn home_directory_real(&self) -> &str {
        match self
            .home_directory
            .as_deref()
            .or(self.home_directory_auto.as_deref())
        {
            Some(d) => d,
            None if self.is_root() => "/root",
            None => "/",
        }
    }

    pub fn home_directory(&self) -> &str {
        match &self.fallback_home_directory {
            Some(d) if self.use_fallback => d,
            _ => self.home_directory_real(),
        }
    }

    pub fn image_path(&self) -> Option<&str> {
        if let Some(p) = self
            .image_path
            .as_deref()
            .or(self.image_path_auto.as_deref())
        {
            return Some(p);
        }
        // For some storage types the image is the home directory itself.
        match self.storage() {
            UserStorage::Classic
            | UserStorage::Directory
            | UserStorage::Subvolume
            | UserStorage::Fscrypt => Some(self.home_directory_real()),
            UserStorage::Luks | UserStorage::Cifs => None,
        }
    }

    fn image_is_blockdev(&self) -> bool {
        self.image_path()
            .is_some_and(|p| path_startswith(p, "/dev/").is_some())
    }

    pub fn cifs_user_name(&self) -> Option<&str> {
        self.cifs_user_name.as_deref().or(self.user_name.as_deref())
    }

    pub fn mount_flags(&self) -> libc::c_ulong {
        (if self.nosuid { libc::MS_NOSUID } else { 0 })
            | (if self.noexec { libc::MS_NOEXEC } else { 0 })
            | (if self.nodev { libc::MS_NODEV } else { 0 })
    }

    fn shell_real(&self) -> &str {
        match &self.shell {
            Some(s) => s,
            None if self.is_root() => "/bin/sh",
            None if self.disposition() == Some(UserDisposition::Regular) => DEFAULT_USER_SHELL,
            None => NOLOGIN,
        }
    }

    pub fn shell(&self) -> &str {
        let shell = self.shell_real();
        match &self.fallback_shell {
            // Who has no login must not get one that way.
            Some(_) if self.use_fallback && is_nologin_shell(shell) => NOLOGIN,
            Some(fallback) if self.use_fallback => fallback,
            _ => shell,
        }
    }

    pub fn real_name(&self) -> Option<&str> {
        self.real_name.as_deref().or(self.user_name.as_deref())
    }

    /// On by default for block devices only: a loopback file with discard is thinly provisioned, and
    /// gives EIO once the disk is full.
    pub fn luks_discard(&self) -> bool {
        self.luks_discard
            .unwrap_or_else(|| self.image_is_blockdev())
    }

    pub fn luks_offline_discard(&self) -> bool {
        if let Some(b) = self.luks_offline_discard {
            return b;
        }
        match self.image_path() {
            None => false,
            Some(p) if path_startswith(p, "/dev/").is_some() => self.luks_discard(),
            Some(_) => true,
        }
    }

    pub fn luks_cipher(&self) -> &str {
        self.luks_cipher.as_deref().unwrap_or("aes")
    }

    pub fn luks_cipher_mode(&self) -> &str {
        self.luks_cipher_mode.as_deref().unwrap_or("xts-plain64")
    }

    pub fn luks_volume_key_size(&self) -> u64 {
        if self.luks_volume_key_size == u64::MAX {
            256 / 8
        } else {
            self.luks_volume_key_size
        }
    }

    pub fn luks_pbkdf_type(&self) -> &str {
        self.luks_pbkdf_type.as_deref().unwrap_or("argon2id")
    }

    /// `u64::MAX` to let libcryptsetup choose.
    pub fn luks_pbkdf_force_iterations(&self) -> u64 {
        match self.luks_pbkdf_force_iterations {
            u64::MAX => u64::MAX,
            n => n.clamp(1, u64::from(u32::MAX)),
        }
    }

    /// In milliseconds steps, which is what libcryptsetup has.
    pub fn luks_pbkdf_time_cost_usec(&self) -> Usec {
        match self.luks_pbkdf_time_cost_usec {
            // libcryptsetup has 2s, which is awfully slow for every login.
            u64::MAX => 500 * USEC_PER_MSEC,
            t => t.div_ceil(USEC_PER_MSEC).min(u64::from(u32::MAX)) * USEC_PER_MSEC,
        }
    }

    /// In steps of 1 KiB, which is what libcryptsetup has.
    pub fn luks_pbkdf_memory_cost(&self) -> u64 {
        match self.luks_pbkdf_memory_cost {
            u64::MAX if self.luks_pbkdf_type() == "pbkdf2" => 0,
            u64::MAX => 64 * 1024 * 1024,
            n => n.div_ceil(1024).min(u64::from(u32::MAX)) * 1024,
        }
    }

    pub fn luks_pbkdf_parallel_threads(&self) -> u64 {
        match self.luks_pbkdf_parallel_threads {
            u64::MAX if self.luks_pbkdf_type() == "pbkdf2" => 0,
            u64::MAX => 1,
            n => n.min(u64::from(u32::MAX)),
        }
    }

    /// A power of two that dm-crypt knows.
    pub fn luks_sector_size(&self) -> u64 {
        match self.luks_sector_size {
            u64::MAX | 0 => 512,
            n => (1u64 << n.ilog2()).clamp(512, 4096),
        }
    }

    pub fn luks_pbkdf_hash_algorithm(&self) -> &str {
        self.luks_pbkdf_hash_algorithm
            .as_deref()
            .unwrap_or("sha512")
    }

    pub fn gid(&self) -> gid_t {
        if gid_is_valid(self.gid) {
            self.gid
        } else {
            self.uid
        }
    }

    /// What the record says, or else follows from the UID. `None` if there is neither.
    pub fn disposition(&self) -> Option<UserDisposition> {
        if self.disposition.is_some() {
            return self.disposition;
        }
        if !uid_is_valid(self.uid) {
            return None;
        }
        Some(if self.is_root() || self.is_nobody() {
            UserDisposition::Intrinsic
        } else if uid_is_system(self.uid) {
            UserDisposition::System
        } else if uid_is_dynamic(self.uid) || uid_is_greeter(self.uid) {
            UserDisposition::Dynamic
        } else if uid_is_container(self.uid) {
            UserDisposition::Container
        } else if uid_is_foreign(self.uid) {
            UserDisposition::Foreign
        } else if self.uid > i32::MAX as uid_t {
            UserDisposition::Reserved
        } else {
            UserDisposition::Regular
        })
    }

    /// `None` for classic records, which do not say.
    pub fn removable(&self) -> Option<bool> {
        if self.removable.is_some() {
            return self.removable;
        }
        match self.storage {
            None | Some(UserStorage::Classic) => None,
            Some(storage) => Some(storage == UserStorage::Luks && self.image_is_blockdev()),
        }
    }

    pub fn ratelimit_interval_usec(&self) -> Usec {
        match self.ratelimit_interval_usec {
            u64::MAX => DEFAULT_RATELIMIT_INTERVAL_USEC,
            t => t,
        }
    }

    pub fn ratelimit_burst(&self) -> u64 {
        match self.ratelimit_burst {
            u64::MAX => DEFAULT_RATELIMIT_BURST,
            n => n,
        }
    }

    /// Whether there is anything the user can authenticate with.
    pub fn can_authenticate(&self) -> bool {
        !self.pkcs11_encrypted_key.is_empty()
            || !self.fido2_hmac_salt.is_empty()
            || !self.hashed_password.is_empty()
    }

    pub fn drop_caches(&self) -> bool {
        self.drop_caches
            .unwrap_or(self.storage() == UserStorage::Fscrypt)
    }

    pub fn auto_resize_mode(&self) -> AutoResizeMode {
        self.auto_resize_mode.unwrap_or(match self.storage() {
            UserStorage::Luks => AutoResizeMode::ShrinkAndGrow,
            _ => AutoResizeMode::Off,
        })
    }

    pub fn rebalance_weight(&self) -> u64 {
        match self.rebalance_weight {
            REBALANCE_WEIGHT_UNSET => REBALANCE_WEIGHT_DEFAULT,
            w => w,
        }
    }

    /// `u64::MAX` if there is none.
    pub fn capability_bounding_set(&self) -> u64 {
        if self.capability_bounding_set.is_empty() {
            return u64::MAX;
        }
        parse_caps_strv(&self.capability_bounding_set)
    }

    /// `u64::MAX` if there is none.
    pub fn capability_ambient_set(&self) -> u64 {
        if self.capability_ambient_set.is_empty() {
            return u64::MAX;
        }
        parse_caps_strv(&self.capability_ambient_set) & self.capability_bounding_set()
    }

    pub fn languages(&self) -> Vec<String> {
        let mut l: Vec<String> = self.preferred_language.iter().cloned().collect();
        strv_extend_strv(&mut l, self.additional_languages.iter().cloned());
        l
    }

    fn tmpfs_limit_scale(&self, limit: &TmpfsLimit) -> u32 {
        if limit.is_set {
            limit.limit_scale
        } else if self.disposition() == Some(UserDisposition::Regular) {
            uint32_scale_from_percent(80)
        } else {
            u32::MAX
        }
    }

    pub fn tmp_limit_scale(&self) -> u32 {
        self.tmpfs_limit_scale(&self.tmp_limit)
    }

    pub fn dev_shm_limit_scale(&self) -> u32 {
        self.tmpfs_limit_scale(&self.dev_shm_limit)
    }

    /// The list of the record, or the default one. `None` if there is neither.
    fn self_modifiable<'a>(
        &'a self,
        list: &'a [String],
        default: &'static [&'static str],
    ) -> Option<Vec<&'a str>> {
        if !list.is_empty() {
            return Some(list.iter().map(String::as_str).collect());
        }
        (self.disposition() == Some(UserDisposition::Regular)).then(|| default.to_vec())
    }

    pub fn self_modifiable_fields(&self) -> Option<Vec<&str>> {
        self.self_modifiable(&self.self_modifiable_fields, DEFAULT_SELF_MODIFIABLE_FIELDS)
    }

    pub fn self_modifiable_blobs(&self) -> Option<Vec<&str>> {
        self.self_modifiable(&self.self_modifiable_blobs, DEFAULT_SELF_MODIFIABLE_BLOBS)
    }

    pub fn self_modifiable_privileged(&self) -> Option<Vec<&str>> {
        self.self_modifiable(
            &self.self_modifiable_privileged,
            DEFAULT_SELF_MODIFIABLE_PRIVILEGED,
        )
    }

    fn remove_self_modifiable_json_fields_common(&self, target: &mut Value) -> Result {
        if !target.is_object() {
            return Err(Errno::EINVAL);
        }
        json::filter(target, &self.self_modifiable_fields().unwrap_or_default())?;
        // The hashes in the manifest stand for the contents of the blobs.
        filter_section(
            target,
            "blobManifest",
            &self.self_modifiable_blobs().unwrap_or_default(),
        )
    }

    /// The record `h` without what this user may change.
    fn remove_self_modifiable_json_fields(&self, h: &UserRecord) -> Result<Value> {
        let (mut v, _) = user_group_record_mangle(&h.json, L::EXTRACT_SIGNABLE | L::PERMISSIVE)?;
        self.remove_self_modifiable_json_fields_common(&mut v)?;

        if let Some(per_machine) = v.get("perMachine") {
            let mut new_per_machine = Vec::new();
            for e in per_machine.as_array().ok_or(Errno::EINVAL)? {
                if !e.is_object() {
                    return Err(Errno::EINVAL);
                }
                // Only entries for this machine may be changed.
                if !per_machine_match(e, DispatchFlags::empty())? {
                    new_per_machine.push(e.clone());
                    continue;
                }
                let mut z = e.clone();
                self.remove_self_modifiable_json_fields_common(&mut z)?;
                if !is_blank_object(&z) {
                    new_per_machine.push(z);
                }
            }
            if new_per_machine.is_empty() {
                json::filter(&mut v, &["perMachine"])?;
            } else {
                json::set_field(&mut v, "perMachine", Value::from(new_per_machine))?;
            }
        }

        filter_section(
            &mut v,
            "privileged",
            &self.self_modifiable_privileged().unwrap_or_default(),
        )?;
        Ok(v)
    }

    /// Whether this user may turn the record into `incoming` without being an administrator.
    ///
    /// What is allowed comes from the current record alone. Otherwise a user could add a field and
    /// the permission to change it at once.
    pub fn self_changes_allowed(&self, incoming: &UserRecord) -> Result<bool> {
        let vc = self.remove_self_modifiable_json_fields(self)?;
        let vi = self.remove_self_modifiable_json_fields(incoming)?;
        Ok(json::equal(&vc, &vi))
    }

    /// When the next login is possible: `u64::MAX` if nothing is known, 0 for right away, or a time
    /// that may be over already.
    pub fn ratelimit_next_try(&self) -> Usec {
        if self.ratelimit_begin_usec == u64::MAX || self.ratelimit_count == u64::MAX {
            return u64::MAX;
        }
        // The clock is probably wrong. That is no reason to refuse logins.
        if self.ratelimit_begin_usec > now(libc::CLOCK_REALTIME) {
            return u64::MAX;
        }
        if self.ratelimit_count < self.ratelimit_burst() {
            return 0;
        }
        usec_add(self.ratelimit_begin_usec, self.ratelimit_interval_usec())
    }

    /// `user_record_equal()`
    pub fn equal(&self, other: &UserRecord) -> bool {
        json::equal(&self.json, &other.json)
    }

    /// Whether both are about the same user.
    pub fn compatible(&self, other: &UserRecord) -> bool {
        (self.mask & other.mask).contains(M::REGULAR)
            && self.user_name == other.user_name
            && self.realm == other.realm
    }

    /// A record without a timestamp is older than one with.
    pub fn compare_last_change(&self, other: &UserRecord) -> std::cmp::Ordering {
        let key = |h: &UserRecord| (h.last_change_usec != u64::MAX).then_some(h.last_change_usec);
        key(self).cmp(&key(other))
    }

    /// Compares only the sections in `mask`.
    pub fn masked_equal(&self, other: &UserRecord, mask: UserRecordMask) -> Result<bool> {
        let masked = |h: &UserRecord| -> Result<Value> {
            if mask.contains(h.mask) {
                return Ok(h.json.clone());
            }
            Ok(
                h.clone_with(L::allow(mask) | L::strip(!mask) | L::PERMISSIVE)?
                    .json,
            )
        };
        Ok(json::equal(&masked(self)?, &masked(other)?))
    }

    /// Whether the user may log in: `ENOLCK` if blocked, `EL2HLT` if not valid yet, `EL3HLT` if not
    /// valid anymore, `ESTALE` if the record is from the future.
    pub fn test_blocked(&self) -> Result {
        if self.locked == Some(true) {
            return Err(Errno::ENOLCK);
        }
        let n = now(libc::CLOCK_REALTIME);
        if self.not_before_usec != u64::MAX && n < self.not_before_usec {
            return Err(Errno::EL2HLT);
        }
        if self.not_after_usec != u64::MAX && n > self.not_after_usec {
            return Err(Errno::EL3HLT);
        }
        if self.last_change_usec != u64::MAX && self.last_change_usec > n {
            return Err(Errno::ESTALE);
        }
        Ok(())
    }

    /// Whether the user has to change the password when logging in. Fine if not, but possible.
    ///
    /// - `EKEYREVOKED`: yes, the administrator says so
    /// - `EOWNERDEAD`: yes, it expired
    /// - `EKEYREJECTED`: it expired, and may not be changed
    /// - `EKEYEXPIRED`: it is about to expire
    /// - `ENETDOWN`: it may expire, but there is no timestamp of the last change
    /// - `EROFS`: neither necessary nor allowed
    /// - `ESTALE`: the last change is in the future, so the clock is probably wrong
    pub fn test_password_change_required(&self) -> Result {
        if self.password_change_now == Some(true) {
            return Err(Errno::EKEYREVOKED);
        }

        let n = now(libc::CLOCK_REALTIME);
        let last = self.last_password_change_usec;
        let (min, max) = (self.password_change_min_usec, self.password_change_max_usec);
        let (warn, inactive) = (
            self.password_change_warn_usec,
            self.password_change_inactive_usec,
        );

        if last != u64::MAX
            && last > n
            && (min != u64::MAX || max != u64::MAX || inactive != u64::MAX)
        {
            return Err(Errno::ESTALE);
        }

        let change_permitted = if min == u64::MAX {
            true
        } else {
            if last == u64::MAX {
                return Err(Errno::ENETDOWN);
            }
            min < u64::MAX - last && n >= last + min
        };

        if max != u64::MAX && max < u64::MAX - last {
            if inactive != u64::MAX && inactive < u64::MAX - max {
                let added = inactive + max;
                if added < u64::MAX - last && n >= last + added {
                    return Err(Errno::EKEYREJECTED);
                }
            }
            let change_before = last + max;
            if n >= change_before {
                return Err(if change_permitted {
                    Errno::EOWNERDEAD
                } else {
                    Errno::EKEYREJECTED
                });
            }
            if warn != u64::MAX && (change_before < warn || n >= change_before - warn) {
                return Err(if change_permitted {
                    Errno::EKEYEXPIRED
                } else {
                    Errno::EROFS
                });
            }
        }

        if change_permitted {
            Ok(())
        } else {
            Err(Errno::EROFS)
        }
    }

    pub fn is_root(&self) -> bool {
        self.uid == 0 || self.user_name.as_deref() == Some("root")
    }

    pub fn is_nobody(&self) -> bool {
        self.uid == UID_NOBODY || self.user_name.as_deref() == Some(NOBODY_USER_NAME)
    }

    /// Whether `user_name` is the name or an alias, with or without the realm.
    pub fn matches_user_name(&self, user_name: &str) -> bool {
        self.user_name.as_deref() == Some(user_name)
            || self.user_name_and_realm_auto.as_deref() == Some(user_name)
            || self.aliases.iter().any(|a| a == user_name)
            || record_name_matches_alias_realm(user_name, &self.aliases, self.realm.as_deref())
    }

    /// `user_record_match()`
    pub fn matches(&self, m: Option<&UserDBMatch>) -> bool {
        let Some(m) = m else { return true };
        if !uid_is_valid(self.uid) || !(m.uid_min..=m.uid_max).contains(&self.uid) {
            return false;
        }
        if !m.has_disposition(self.disposition()) || (!m.uuid.is_null() && m.uuid != self.uuid) {
            return false;
        }
        if m.fuzzy_names.is_empty() {
            return true;
        }
        let names = [
            self.user_name.as_deref(),
            self.user_name_and_realm(),
            self.real_name.as_deref(),
            self.email_address.as_deref(),
            self.cifs_user_name.as_deref(),
        ];
        user_name_fuzzy_match(names.into_iter().flatten(), &m.fuzzy_names)
            || user_name_fuzzy_match(self.aliases.iter().map(String::as_str), &m.fuzzy_names)
    }
}

fn is_blank_object(v: &Value) -> bool {
    v.is_null() || v.as_object().is_some_and(json::Map::is_empty)
}

/// Drops fields from an object in `v`, and the object as well if nothing is left of it.
fn filter_section(v: &mut Value, section: &str, allowed: &[&str]) -> Result {
    let Some(mut s) = v.get(section).cloned() else {
        return Ok(());
    };
    json::filter(&mut s, allowed)?;
    if is_blank_object(&s) {
        json::filter(v, &[section])?;
    } else {
        json::set_field(v, section, s)?;
    }
    Ok(())
}

fn parse_caps_strv(l: &[String]) -> u64 {
    let mut c = 0;
    for i in l {
        match capability_from_name(i) {
            Ok(cap) => c |= 1u64 << cap,
            Err(e) => {
                log_debug_errno!(e, "Don't know capability '{i}', ignoring");
            }
        }
    }
    c
}

/// Whether `name` is an alias, followed by '@' and the realm.
pub fn record_name_matches_alias_realm(
    name: &str,
    aliases: &[String],
    realm: Option<&str>,
) -> bool {
    match (name.rsplit_once('@'), realm) {
        (Some((alias, suffix)), Some(realm)) => {
            suffix == realm && aliases.iter().any(|a| a == alias)
        }
        _ => false,
    }
}

/// See docs/USER_RECORD_BULK_DIRS.md.
pub fn suitable_blob_filename(name: &str) -> bool {
    filename_is_valid(name) && in_charset(name, URI_UNRESERVED) && !name.starts_with('.')
}

/// What to look for. The IDs are GIDs when it is about groups.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserDBMatch {
    pub fuzzy_names: Vec<String>,
    /// One bit per [`UserDisposition`].
    pub disposition_mask: u64,
    pub uid_min: uid_t,
    pub uid_max: uid_t,
    pub uuid: Id128,
}

pub const USER_DISPOSITION_MASK_ALL: u64 = (1 << UserDisposition::COUNT) - 1;

impl Default for UserDBMatch {
    /// `USERDB_MATCH_NULL`: everything matches.
    fn default() -> Self {
        Self {
            fuzzy_names: Vec::new(),
            disposition_mask: USER_DISPOSITION_MASK_ALL,
            uid_min: 0,
            uid_max: UID_INVALID - 1,
            uuid: Id128::NULL,
        }
    }
}

impl UserDBMatch {
    /// For lookups of root and system users that must not find nobody.
    pub fn root_and_system() -> Self {
        Self {
            disposition_mask: disposition_bit(UserDisposition::Intrinsic)
                | disposition_bit(UserDisposition::System),
            uid_max: UID_NOBODY - 1,
            ..Self::default()
        }
    }

    pub fn is_set(&self) -> bool {
        !self.fuzzy_names.is_empty()
            || self.disposition_mask & USER_DISPOSITION_MASK_ALL != USER_DISPOSITION_MASK_ALL
            || self.uid_min > 0
            || self.uid_max < UID_INVALID - 1
            || !self.uuid.is_null()
    }

    pub(crate) fn has_disposition(&self, d: Option<UserDisposition>) -> bool {
        d.is_some_and(|d| self.disposition_mask & disposition_bit(d) != 0)
    }
}

pub fn disposition_bit(d: UserDisposition) -> u64 {
    1 << d as u64
}

/// Whether one of the names contains or resembles one of the search strings.
pub fn user_name_fuzzy_match<'a>(
    names: impl IntoIterator<Item = &'a str>,
    matches: &[String],
) -> bool {
    names.into_iter().any(|n| {
        let lcn = n.to_ascii_lowercase();
        matches.iter().any(|m| {
            let lc = m.to_ascii_lowercase();
            // Short strings resemble too much.
            lcn.contains(&lc) || (lc.len() >= 5 && strlevenshtein(&lcn, &lc) < 3)
        })
    })
}

pub fn json_dispatch_dispositions_mask(
    name: &str,
    v: &Value,
    flags: DispatchFlags,
    mask: &mut u64,
) -> Result {
    let array = match v.kind() {
        Kind::Null => {
            *mask = u64::MAX;
            return Ok(());
        }
        Kind::Array(a) => a,
        _ => refuse!(v, flags, EINVAL, "JSON field '{name}' is not an array."),
    };
    let mut m = 0;
    for e in array {
        let Some(a) = e.as_str() else {
            refuse!(
                v,
                flags,
                EINVAL,
                "JSON field '{name}' is not an array of strings."
            );
        };
        let Some(d) = UserDisposition::from_string(a) else {
            return Err(json::json_log_errno_field!(
                e,
                flags,
                Errno::EINVAL,
                "JSON field '{name}' contains an invalid user disposition type: {a}"
            ));
        };
        m |= disposition_bit(d);
    }
    *mask = m;
    Ok(())
}
