//! `src/home/user-record-util.c`

use std::os::fd::AsFd;

use indexmap::IndexMap;
use libc::{gid_t, uid_t};
use nix::unistd::{Whence, lseek};
use sd_basic::errno::errno_is_xattr_absent;
use sd_basic::hexdecoct::hexmem;
use sd_basic::id128::{Id128, sd_id128_get_machine};
use sd_basic::libcrypt_util::{hash_password, test_password_many, test_password_one};
use sd_basic::mountpoint_util::path_is_mount_point;
use sd_basic::path_util::{path_equal, path_join, path_startswith, path_startswith_set};
use sd_basic::recovery_key::normalize_recovery_key;
use sd_basic::sha256::sha256_fd;
use sd_basic::stat_util::{dir_is_empty, is_dir};
use sd_basic::strv::{strv_extend_strv, strv_uniq};
use sd_basic::time::{now, usec_add};
use sd_basic::user_util::{get_home_root, gid_is_valid, uid_is_valid};
use sd_basic::xattr_util::getxattr_malloc;
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno};
use sd_bus::error::{BusResult, Error};
use sd_bus::names::SD_BUS_ERROR_INVALID_ARGS;
use sd_shared::log_error_synthetic;
use sd_userdb::user_record::{
    BLOB_DIR_MAX_SIZE, REBALANCE_WEIGHT_OFF, REBALANCE_WEIGHT_UNSET, per_machine_id_match,
    user_record_build_image_path,
};
use sd_userdb::{
    GroupRecord, UserDisposition, UserRecord, UserRecordLoadFlags as L, UserRecordMask as M,
    UserStorage,
};
use sd_varlink::json::{self, Builder, DispatchFlags, Value};

use crate::home_util::{
    BlobFds, home_system_blob_dir, suitable_image_path, suitable_realm, suitable_user_name,
};

/// In snake_case, unlike all other fields, so that no legitimate record ever wants to have it.
pub const HOMEWORK_BLOB_FDMAP_FIELD: &str = "__systemd_homework_internal_blob_fdmap";

/// An object with one field.
fn object(key: &str, value: impl Into<Value>) -> Value {
    Builder::new().pair(key, value).build()
}

/// Fills in the record of a home from just a user name and an image path.
pub fn user_record_synthesize(
    h: &mut UserRecord,
    user_name: &str,
    realm: Option<&str>,
    image_path: &str,
    storage: UserStorage,
    uid: uid_t,
    gid: gid_t,
) -> Result {
    if !h.json.is_null() {
        return Err(Errno::EBUSY);
    }
    if !suitable_user_name(user_name) {
        return Err(Errno::EINVAL);
    }
    if let Some(realm) = realm
        && !suitable_realm(realm)?
    {
        return Err(Errno::EINVAL);
    }
    if !suitable_image_path(image_path) {
        return Err(Errno::EINVAL);
    }

    let mid = sd_id128_get_machine()?.to_string();
    let hd = path_join(&[&get_home_root(), user_name]);
    let binding = Builder::new()
        .string("imagePath", image_path)
        .string("homeDirectory", hd.as_str())
        .string("storage", storage.as_str())
        .unsigned("uid", uid)
        .unsigned("gid", gid);
    h.json = Builder::new()
        .string("userName", user_name)
        .string_non_empty("realm", realm)
        .string("disposition", "regular")
        .pair("binding", object(&mid, binding))
        .build();

    h.user_name = Some(user_name.to_owned());
    h.realm = realm.map(str::to_owned);
    h.user_name_and_realm_auto = realm.map(|r| format!("{user_name}@{r}"));
    h.image_path = Some(image_path.to_owned());
    h.home_directory = Some(hd);
    h.storage = Some(storage);
    h.uid = uid;
    h.mask = M::REGULAR | M::BINDING;
    Ok(())
}

pub fn group_record_synthesize(g: &mut GroupRecord, h: &UserRecord) -> Result {
    if !g.json.is_null() {
        return Err(Errno::EBUSY);
    }
    let mid = sd_id128_get_machine()?.to_string();
    let un = h.user_name.clone().ok_or(Errno::EINVAL)?;

    let mut b = Builder::new()
        .string("groupName", un.as_str())
        .string_non_empty("realm", h.realm.as_deref())
        .string(
            "description",
            format!("Primary Group of User {un}").as_str(),
        )
        .pair("binding", object(&mid, object("gid", h.gid())));
    if h.disposition.is_some() {
        b = b.string("disposition", h.disposition().map(UserDisposition::as_str));
    }
    g.json = b
        .pair("status", object(&mid, object("service", "io.systemd.Home")))
        .build();

    g.group_name_and_realm_auto = h.realm.as_ref().map(|r| format!("{un}@{r}"));
    g.group_name = Some(un);
    g.realm = h.realm.clone();
    g.gid = h.gid();
    g.disposition = h.disposition;
    g.mask = M::REGULAR | M::BINDING;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserReconcileMode {
    Any,
    /// The host version must be newer than the embedded version.
    RequireNewer,
    /// Similar, but they may also be equal.
    RequireNewerOrEqual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserReconcile {
    HostWon,
    EmbeddedWon,
    Identical,
}

/// Decides between the record of the host and the one embedded in a home directory, and returns the winner
/// with the binding of the host and without secrets.
///
/// `EINVAL` if one of them is not valid, `EREMCHG` if they are not about the same user, `ESTALE` if the
/// embedded record is as new as or newer than the one of the host, and `mode` does not allow that.
pub fn user_record_reconcile(
    host: &UserRecord,
    embedded: &UserRecord,
    mode: UserReconcileMode,
) -> Result<(UserReconcile, UserRecord)> {
    if host.json.is_null() || embedded.json.is_null() {
        return Err(Errno::EINVAL);
    }
    if !(embedded.mask & host.mask).contains(M::REGULAR) {
        return Err(Errno::EINVAL);
    }
    if !host.compatible(embedded) {
        return Err(Errno::EREMCHG);
    }
    if embedded.mask.intersects(M::SECRET | M::BINDING) {
        return Err(Errno::EINVAL);
    }

    // The newer one wins, and in doubt the embedded one.
    let (h, e) = (host.last_change_usec, embedded.last_change_usec);
    let result = if h != u64::MAX && (e == u64::MAX || h > e) {
        UserReconcile::HostWon
    } else if h == e {
        if host.masked_equal(embedded, M::REGULAR | M::PRIVILEGED | M::PER_MACHINE)? {
            if mode == UserReconcileMode::RequireNewer {
                return Err(Errno::ESTALE);
            }
            UserReconcile::Identical
        } else {
            UserReconcile::HostWon
        }
    } else {
        if mode == UserReconcileMode::RequireNewerOrEqual {
            return Err(Errno::ESTALE);
        }
        let mut extended = embedded.json.clone();
        if let Some(binding) = host.json.get("binding") {
            json::set_field(&mut extended, "binding", binding.clone())?;
        }
        let merged = UserRecord::load(&extended, L::LOAD_MASK_SECRET | L::PERMISSIVE)?;
        return Ok((UserReconcile::EmbeddedWon, merged));
    };
    Ok((
        result,
        host.clone_with(L::LOAD_MASK_SECRET | L::PERMISSIVE)?,
    ))
}

/// What user_record_add_binding() adds. Everything that is not set stays as it is in the record.
#[derive(Clone, Copy, Debug)]
pub struct UserBinding<'a> {
    pub storage: Option<UserStorage>,
    pub image_path: Option<&'a str>,
    pub partition_uuid: Id128,
    pub luks_uuid: Id128,
    pub fs_uuid: Id128,
    pub luks_cipher: Option<&'a str>,
    pub luks_cipher_mode: Option<&'a str>,
    pub luks_volume_key_size: u64,
    pub file_system_type: Option<&'a str>,
    pub home_directory: Option<&'a str>,
    pub uid: uid_t,
    pub gid: gid_t,
}

impl Default for UserBinding<'_> {
    fn default() -> Self {
        Self {
            storage: None,
            image_path: None,
            partition_uuid: Id128::NULL,
            luks_uuid: Id128::NULL,
            fs_uuid: Id128::NULL,
            luks_cipher: None,
            luks_cipher_mode: None,
            luks_volume_key_size: u64::MAX,
            file_system_type: None,
            home_directory: None,
            uid: uid_t::MAX,
            gid: gid_t::MAX,
        }
    }
}

pub fn user_record_add_binding(h: &mut UserRecord, b: &UserBinding<'_>) -> Result {
    if h.json.is_null() {
        return Err(Errno::EUNATCH);
    }
    let blob = path_join(&[
        &home_system_blob_dir(),
        h.user_name.as_deref().ok_or(Errno::EINVAL)?,
    ]);
    let mid = sd_id128_get_machine()?.to_string();

    let ip_auto = match b.storage {
        Some(storage) if b.image_path.is_none() && h.image_path.is_none() => {
            let name = h.user_name_and_realm().ok_or(Errno::EINVAL)?;
            user_record_build_image_path(storage, name)
        }
        _ => None,
    };

    let uuid = |id: Id128| (!id.is_null()).then(|| id.to_uuid_string());
    let mut entry = Builder::new().string("blobDirectory", blob.as_str());
    for (name, value) in [
        ("imagePath", b.image_path.map(str::to_owned)),
        ("partitionUuid", uuid(b.partition_uuid)),
        ("luksUuid", uuid(b.luks_uuid)),
        ("fileSystemUuid", uuid(b.fs_uuid)),
        ("luksCipher", b.luks_cipher.map(str::to_owned)),
        ("luksCipherMode", b.luks_cipher_mode.map(str::to_owned)),
    ] {
        if let Some(value) = value {
            entry = entry.string(name, value.as_str());
        }
    }
    entry = entry.unsigned_not_equal("luksVolumeKeySize", b.luks_volume_key_size, u64::MAX);
    if let Some(fstype) = b.file_system_type {
        entry = entry.string("fileSystemType", fstype);
    }
    if let Some(hd) = b.home_directory {
        entry = entry.string("homeDirectory", hd);
    }
    if uid_is_valid(b.uid) {
        entry = entry.unsigned("uid", b.uid);
    }
    if gid_is_valid(b.gid) {
        entry = entry.unsigned("gid", b.gid);
    }
    if let Some(storage) = b.storage {
        entry = entry.string("storage", storage.as_str());
    }
    let mut new_binding_entry = entry.build();

    let mut binding = h.json.get("binding").cloned().unwrap_or(Value::Null);
    if let Some(be) = binding.get(&mid) {
        let mut be = be.clone();
        json::merge_object(&mut be, &new_binding_entry)?;
        new_binding_entry = be;
    }
    json::set_field(&mut binding, &mid, new_binding_entry)?;
    json::set_field(&mut h.json, "binding", binding)?;

    h.blob_directory = Some(blob);
    if b.storage.is_some() {
        h.storage = b.storage;
    }
    if let Some(ip) = b.image_path {
        h.image_path = Some(ip.to_owned());
    }
    if ip_auto.is_some() {
        h.image_path_auto = ip_auto;
    }
    for (field, id) in [
        (&mut h.partition_uuid, b.partition_uuid),
        (&mut h.luks_uuid, b.luks_uuid),
        (&mut h.file_system_uuid, b.fs_uuid),
    ] {
        if !id.is_null() {
            *field = id;
        }
    }
    for (field, s) in [
        (&mut h.luks_cipher, b.luks_cipher),
        (&mut h.luks_cipher_mode, b.luks_cipher_mode),
        (&mut h.file_system_type, b.file_system_type),
        (&mut h.home_directory, b.home_directory),
    ] {
        if let Some(s) = s {
            *field = Some(s.to_owned());
        }
    }
    if b.luks_volume_key_size != u64::MAX {
        h.luks_volume_key_size = b.luks_volume_key_size;
    }
    if uid_is_valid(b.uid) {
        h.uid = b.uid;
    }
    if gid_is_valid(b.gid) {
        h.gid = b.gid;
    }
    h.mask |= M::BINDING;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserTest {
    /// The storage has no image paths.
    Undefined,
    Absent,
    Exists,
    /// The image exists, but is marked as dirty.
    Dirty,
    /// The home directory is there.
    Mounted,
    /// The block device exists, but it is not known whether it is the right one.
    Maybe,
}

pub fn user_record_test_home_directory(h: &UserRecord) -> Result<UserTest> {
    let hd = h.home_directory();

    match is_dir(hd, false) {
        Err(Errno::ENOENT) => return Ok(UserTest::Absent),
        Err(e) => return Err(e),
        Ok(false) => return Err(Errno::ENOTDIR),
        Ok(true) => {}
    }
    if path_is_mount_point(hd)? {
        return Ok(UserTest::Mounted);
    }

    // Where the image is the home directory itself, it may have contents.
    if matches!(
        h.storage(),
        UserStorage::Classic
            | UserStorage::Directory
            | UserStorage::Subvolume
            | UserStorage::Fscrypt
    ) && h.image_path().is_some_and(|ip| path_equal(ip, hd))
    {
        return Ok(UserTest::Exists);
    }
    if !dir_is_empty(hd, false)? {
        return Err(Errno::EBUSY);
    }
    Ok(UserTest::Exists)
}

pub fn user_record_test_home_directory_and_warn(h: &UserRecord) -> Result<UserTest> {
    let hd = h.home_directory();
    user_record_test_home_directory(h).map_err(|e| match e {
        Errno::ENXIO => log_error_synthetic!(e, "User record lacks home directory, refusing."),
        Errno::ENOTDIR => {
            log_error_synthetic!(e, "Home directory {hd} is not a directory, refusing.")
        }
        Errno::EBUSY => {
            log_error_synthetic!(
                e,
                "Home directory {hd} exists, is not mounted but populated, refusing."
            )
        }
        _ => log_error_errno!(e, "Failed to test whether the home directory {hd} exists"),
    })
}

pub fn user_record_test_image_path(h: &UserRecord) -> Result<UserTest> {
    if h.storage() == UserStorage::Cifs {
        return Ok(UserTest::Undefined);
    }
    let ip = h.image_path().ok_or(Errno::ENXIO)?;
    let st = match nix::sys::stat::stat(ip) {
        Err(Errno::ENOENT) => return Ok(UserTest::Absent),
        r => r?,
    };
    let is = |fmt| st.st_mode & libc::S_IFMT == fmt;

    match h.storage() {
        UserStorage::Luks if is(libc::S_IFREG) => {
            match getxattr_malloc(ip, "user.home-dirty") {
                Ok(x) if x == b"1" => return Ok(UserTest::Dirty),
                Ok(_) => {}
                Err(e) if errno_is_xattr_absent(e) => {}
                Err(e) => {
                    log_debug_errno!(e, "Unable to read dirty xattr off image file, ignoring");
                }
            }
            Ok(UserTest::Exists)
        }
        UserStorage::Luks if is(libc::S_IFBLK) => {
            // Nobody knows what /dev/sdb1 refers to today, but a path with an ID or a label is unambiguous.
            let by_id = [
                "/dev/disk/by-uuid/",
                "/dev/disk/by-partuuid/",
                "/dev/disk/by-partlabel/",
                "/dev/disk/by-label/",
            ];
            Ok(if path_startswith_set(ip, &by_id).is_some() {
                UserTest::Exists
            } else {
                UserTest::Maybe
            })
        }
        UserStorage::Luks => Err(Errno::EBADFD),
        _ if is(libc::S_IFDIR) => Ok(UserTest::Exists),
        _ => Err(Errno::ENOTDIR),
    }
}

pub fn user_record_test_image_path_and_warn(h: &UserRecord) -> Result<UserTest> {
    user_record_test_image_path(h).map_err(|e| {
        let ip = h.image_path().unwrap_or("(null)");
        match e {
            Errno::ENXIO => log_error_synthetic!(e, "User record lacks image path, refusing."),
            Errno::EBADFD => {
                log_error_synthetic!(
                    e,
                    "Image path {ip} is not a regular file or block device, refusing."
                )
            }
            Errno::ENOTDIR => {
                log_error_synthetic!(e, "Image path {ip} is not a directory, refusing.")
            }
            _ => log_error_errno!(e, "Failed to test whether image path {ip} exists"),
        }
    })
}

/// Whether one of the passwords of `secret` is one of the record. `ENOKEY` if not, `ENXIO` if it has none.
pub fn user_record_test_password(h: &UserRecord, secret: &UserRecord) -> Result {
    if h.hashed_password.is_empty() {
        return Err(Errno::ENXIO);
    }
    for i in &secret.password {
        if test_password_many(&h.hashed_password, i)? {
            return Ok(());
        }
    }
    Err(Errno::ENOKEY)
}

/// The same for the recovery keys.
pub fn user_record_test_recovery_key(h: &UserRecord, secret: &UserRecord) -> Result {
    if h.recovery_key.is_empty() {
        return Err(Errno::ENXIO);
    }
    for i in &secret.password {
        for key in &h.recovery_key {
            let mangled;
            let p = if key.kind.as_deref() == Some("modhex64") {
                // Makes it independent of case and dashes.
                mangled = match normalize_recovery_key(i) {
                    Err(Errno::EINVAL) => continue,
                    r => r?,
                };
                &mangled
            } else {
                i
            };
            if test_password_one(key.hashed_password.as_deref().ok_or(Errno::EINVAL)?, p)? {
                return Ok(());
            }
        }
    }
    Err(Errno::ENOKEY)
}

/// Sets a field in the `perMachine` entry that is about this machine only, and makes one if there is none.
fn set_per_machine_field(h: &mut UserRecord, field: &str, value: Value) -> Result {
    if h.json.is_null() {
        return Err(Errno::EUNATCH);
    }
    let midv = Value::String(sd_id128_get_machine()?.to_string());
    let midav = Value::Array(vec![midv.clone()]);

    let mut array = match h.json.get("perMachine") {
        Some(v) => v.as_array().ok_or(Errno::EINVAL)?.clone(),
        None => Vec::new(),
    };
    // Later entries override earlier ones, so an entry after ours that applies as well invalidates it.
    let mut idx = None;
    for (i, e) in array.iter().enumerate() {
        match e.as_object().ok_or(Errno::EINVAL)?.get("matchMachineId") {
            None => idx = None,
            Some(m) if json::equal(m, &midv) || json::equal(m, &midav) => idx = Some(i),
            Some(m) => {
                if per_machine_id_match(m, DispatchFlags::PERMISSIVE)? {
                    idx = None;
                }
            }
        }
    }
    let idx = idx.unwrap_or_else(|| {
        array.push(object("matchMachineId", midav));
        array.len() - 1
    });
    json::set_field(&mut array[idx], field, value)?;
    json::set_field(&mut h.json, "perMachine", Value::Array(array))?;
    h.mask |= M::PER_MACHINE;
    Ok(())
}

pub fn user_record_set_disk_size(h: &mut UserRecord, disk_size: u64) -> Result {
    set_per_machine_field(h, "diskSize", disk_size.into())?;
    h.disk_size = disk_size;
    Ok(())
}

/// `ECHRNG` if the clock has gone back since the last change.
pub fn user_record_update_last_changed(h: &mut UserRecord, with_password: bool) -> Result {
    if h.json.is_null() {
        return Err(Errno::EUNATCH);
    }
    let n = now(libc::CLOCK_REALTIME);
    for last in [h.last_change_usec, h.last_password_change_usec] {
        if last != u64::MAX && last >= n {
            return Err(Errno::ECHRNG);
        }
    }

    json::set_field(&mut h.json, "lastChangeUSec", n.into())?;
    if with_password {
        json::set_field(&mut h.json, "lastPasswordChangeUSec", n.into())?;
        h.last_password_change_usec = n;
    }
    h.last_change_usec = n;
    h.mask |= M::REGULAR;
    Ok(())
}

fn is_blank_object(v: &Value) -> bool {
    v.is_null() || v.as_object().is_some_and(json::Map::is_empty)
}

/// Sets the hashes of these passwords, or adds them if `extend` is set.
pub fn user_record_make_hashed_password(
    h: &mut UserRecord,
    secret: &[String],
    extend: bool,
) -> Result {
    let mut np = Vec::new();
    if extend {
        np.clone_from(&h.hashed_password);
        strv_uniq(&mut np);
    }
    for i in secret {
        np.push(hash_password(i)?);
    }

    let mut privileged = h.json.get("privileged").cloned().unwrap_or(Value::Null);
    if np.is_empty() {
        json::filter(&mut privileged, &["hashedPassword"])?;
    } else {
        json::set_field(&mut privileged, "hashedPassword", json::strv(&np))?;
    }
    h.mask.set(M::PRIVILEGED, !is_blank_object(&privileged));
    json::set_field(&mut h.json, "privileged", privileged)?;
    h.hashed_password = np;
    Ok(())
}

/// The new list for a field of `secret`, `None` if there is nothing to do.
fn set_secret_strv(
    h: &mut UserRecord,
    field: &str,
    old: &[String],
    new: &[String],
    prepend: bool,
) -> Result<Option<Vec<String>>> {
    if !prepend && old == new {
        return Ok(None);
    }
    let mut e = new.to_vec();
    if prepend {
        strv_extend_strv(&mut e, old, true);
    }
    strv_uniq(&mut e);
    if prepend && old == e {
        return Ok(None);
    }

    let mut w = h.json.get("secret").cloned().unwrap_or(Value::Null);
    if e.is_empty() {
        json::filter(&mut w, &[field])?;
    } else {
        json::set_field(&mut w, field, json::strv(&e))?;
    }
    h.mask.set(M::SECRET, !is_blank_object(&w));
    json::set_field(&mut h.json, "secret", w)?;
    Ok(Some(e))
}

pub fn user_record_set_password(h: &mut UserRecord, password: &[String], prepend: bool) -> Result {
    let old = std::mem::take(&mut h.password);
    let r = set_secret_strv(h, "password", &old, password, prepend);
    h.password = match &r {
        Ok(Some(e)) => e.clone(),
        _ => old,
    };
    r.map(drop)
}

pub fn user_record_set_token_pin(h: &mut UserRecord, pin: &[String], prepend: bool) -> Result {
    let old = std::mem::take(&mut h.token_pin);
    let r = set_secret_strv(h, "tokenPin", &old, pin, prepend);
    h.token_pin = match &r {
        Ok(Some(e)) => e.clone(),
        _ => old,
    };
    r.map(drop)
}

fn set_secret_tristate(h: &mut UserRecord, field: &str, b: Option<bool>) -> Result {
    let mut w = h.json.get("secret").cloned().unwrap_or(Value::Null);
    match b {
        None => {
            json::filter(&mut w, &[field])?;
        }
        Some(b) => json::set_field(&mut w, field, b.into())?,
    }
    let blank = is_blank_object(&w);
    if blank {
        json::filter(&mut h.json, &["secret"])?;
    } else {
        json::set_field(&mut h.json, "secret", w)?;
    }
    h.mask.set(M::SECRET, !blank);
    Ok(())
}

pub fn user_record_set_pkcs11_protected_authentication_path_permitted(
    h: &mut UserRecord,
    b: Option<bool>,
) -> Result {
    set_secret_tristate(h, "pkcs11ProtectedAuthenticationPathPermitted", b)?;
    h.pkcs11_protected_authentication_path_permitted = b;
    Ok(())
}

pub fn user_record_set_fido2_user_presence_permitted(
    h: &mut UserRecord,
    b: Option<bool>,
) -> Result {
    set_secret_tristate(h, "fido2UserPresencePermitted", b)?;
    h.fido2_user_presence_permitted = b;
    Ok(())
}

pub fn user_record_set_fido2_user_verification_permitted(
    h: &mut UserRecord,
    b: Option<bool>,
) -> Result {
    set_secret_tristate(h, "fido2UserVerificationPermitted", b)?;
    h.fido2_user_verification_permitted = b;
    Ok(())
}

/// The field is dropped from all `perMachine` entries as well, since these would override it.
pub fn user_record_set_password_change_now(h: &mut UserRecord, b: Option<bool>) -> Result {
    let mut w = h.json.clone();
    match b {
        None => {
            json::filter(&mut w, &["passwordChangeNow"])?;
        }
        Some(b) => json::set_field(&mut w, "passwordChangeNow", b.into())?,
    }

    if let Some(per_machine) = w.get("perMachine") {
        let mut array = Vec::new();
        for e in per_machine.as_array().into_iter().flatten() {
            let mut z = Value::Object(e.as_object().ok_or(Errno::EINVAL)?.clone());
            json::filter(&mut z, &["passwordChangeNow"])?;
            let empty = z.as_object().is_some_and(|z| {
                z.keys()
                    .all(|k| ["matchMachineId", "matchHostname"].contains(&k.as_str()))
            });
            if !empty {
                array.push(z);
            }
        }
        h.mask.set(M::PER_MACHINE, !array.is_empty());
        if array.is_empty() {
            json::filter(&mut w, &["perMachine"])?;
        } else {
            json::set_field(&mut w, "perMachine", Value::Array(array))?;
        }
    }
    h.password_change_now = b;
    h.json = w;
    Ok(())
}

pub fn user_record_merge_secret(h: &mut UserRecord, secret: &UserRecord) -> Result {
    user_record_set_password(h, &secret.password, true)?;
    user_record_set_token_pin(h, &secret.token_pin, true)?;
    if let b @ Some(_) = secret.pkcs11_protected_authentication_path_permitted {
        user_record_set_pkcs11_protected_authentication_path_permitted(h, b)?;
    }
    if let b @ Some(_) = secret.fido2_user_presence_permitted {
        user_record_set_fido2_user_presence_permitted(h, b)?;
    }
    if let b @ Some(_) = secret.fido2_user_verification_permitted {
        user_record_set_fido2_user_verification_permitted(h, b)?;
    }
    Ok(())
}

fn set_status_fields(h: &mut UserRecord, fields: [(&str, u64); 2]) -> Result {
    let mid = sd_id128_get_machine()?.to_string();
    let mut w = h.json.get("status").cloned().unwrap_or(Value::Null);
    let mut z = w.get(&mid).cloned().unwrap_or(Value::Null);
    for (field, value) in fields {
        json::set_field(&mut z, field, value.into())?;
    }
    json::set_field(&mut w, &mid, z)?;
    json::set_field(&mut h.json, "status", w)?;
    h.mask |= M::STATUS;
    Ok(())
}

/// The next value of a counter that may be unset, and saturates.
fn next_count(counter: u64) -> u64 {
    match counter {
        u64::MAX => 1,
        c if c == u64::MAX - 1 => c,
        c => c + 1,
    }
}

pub fn user_record_good_authentication(h: &mut UserRecord) -> Result {
    let counter = next_count(h.good_authentication_counter);
    let usec = now(libc::CLOCK_REALTIME);
    set_status_fields(
        h,
        [
            ("goodAuthenticationCounter", counter),
            ("lastGoodAuthenticationUSec", usec),
        ],
    )?;
    h.good_authentication_counter = counter;
    h.last_good_authentication_usec = usec;
    Ok(())
}

pub fn user_record_bad_authentication(h: &mut UserRecord) -> Result {
    let counter = next_count(h.bad_authentication_counter);
    let usec = now(libc::CLOCK_REALTIME);
    set_status_fields(
        h,
        [
            ("badAuthenticationCounter", counter),
            ("lastBadAuthenticationUSec", usec),
        ],
    )?;
    h.bad_authentication_counter = counter;
    h.last_bad_authentication_usec = usec;
    Ok(())
}

/// Counts an attempt. Returns false if the limit is hit.
pub fn user_record_ratelimit(h: &mut UserRecord) -> Result<bool> {
    let usec = now(libc::CLOCK_REALTIME);
    let begin = h.ratelimit_begin_usec;

    let (begin, count) = if begin != u64::MAX && begin > usec {
        log_debug!(
            "Rate limit timestamp is in the future, assuming incorrect system clock, resetting limit."
        );
        (usec, 1)
    } else if begin == u64::MAX || usec_add(begin, h.ratelimit_interval_usec()) <= usec {
        (usec, 1)
    } else if h.ratelimit_count < h.ratelimit_burst() {
        (begin, h.ratelimit_count + 1)
    } else {
        return Ok(false);
    };

    set_status_fields(
        h,
        [("rateLimitBeginUSec", begin), ("rateLimitCount", count)],
    )?;
    h.ratelimit_begin_usec = begin;
    h.ratelimit_count = count;
    Ok(true)
}

/// Whether systemd-homed can manage such a user.
///
/// # Panics
///
/// If the record has a binding, where the blob directory is not the user's choice.
#[expect(
    clippy::panic_in_result_fn,
    reason = "upstream asserts this as well: only a mistake of the caller can violate it"
)]
pub fn user_record_is_supported(hr: &UserRecord) -> BusResult {
    let invalid = |message: &str| Err(Error::new(SD_BUS_ERROR_INVALID_ARGS, message));

    if hr
        .disposition
        .is_some_and(|d| d != UserDisposition::Regular)
    {
        return invalid("Cannot manage anything but regular users.");
    }
    if hr.storage == Some(UserStorage::Classic) {
        return invalid("User record has storage type this service cannot manage.");
    }
    if gid_is_valid(hr.gid) && hr.uid != hr.gid {
        return invalid("User record has to have matching UID/GID fields.");
    }
    if hr
        .service
        .as_deref()
        .is_some_and(|s| s != "io.systemd.Home")
    {
        return invalid("Not accepted with service not matching io.systemd.Home.");
    }
    if hr.blob_directory.is_some() {
        assert!(
            !hr.mask.contains(M::BINDING),
            "the blob directory may come from the binding"
        );
        return invalid("Cannot manage custom blob directories.");
    }
    if hr.json.get(HOMEWORK_BLOB_FDMAP_FIELD).is_some() {
        return invalid("User record contains unsafe internal fields.");
    }
    Ok(())
}

/// Only encrypted images below /home are rebalanced.
pub fn user_record_shall_rebalance(h: &UserRecord) -> bool {
    h.rebalance_weight() != REBALANCE_WEIGHT_OFF
        && h.storage() == UserStorage::Luks
        && h.image_path()
            .is_some_and(|ip| path_startswith(ip, &get_home_root()).is_some())
}

pub fn user_record_set_rebalance_weight(h: &mut UserRecord, weight: u64) -> Result {
    // An explicit null overrides the setting outside of perMachine.
    let value = if weight == REBALANCE_WEIGHT_UNSET {
        Value::Null
    } else {
        weight.into()
    };
    set_per_machine_field(h, "rebalanceWeight", value)?;
    h.rebalance_weight = weight;
    Ok(())
}

/// Makes a `blobManifest` for these files, or checks that the existing one is about exactly them. An error
/// comes with the name of the file it is about, if any.
pub fn user_record_ensure_blob_manifest(
    h: &mut UserRecord,
    blobs: &BlobFds,
) -> std::result::Result<(), (Errno, Option<String>)> {
    if !h.blob_manifest.is_empty() {
        let same = h.blob_manifest.len() == blobs.len()
            && h.blob_manifest.keys().all(|k| blobs.contains_key(k));
        return if same {
            Ok(())
        } else {
            Err((Errno::EINVAL, None))
        };
    }

    let mut manifest = IndexMap::new();
    let mut v = Value::Null;
    let mut total_size: u64 = 0;
    for (filename, fd) in blobs {
        let hash = (|| {
            let initial = lseek(fd.as_fd(), 0, Whence::SeekCur)?;
            let hash = sha256_fd(fd.as_fd(), BLOB_DIR_MAX_SIZE)?;
            let end = lseek(fd.as_fd(), 0, Whence::SeekCur)?;
            let size = end.checked_sub(initial).ok_or(Errno::EOVERFLOW)?;
            total_size = total_size.saturating_add(size as u64);
            if total_size > BLOB_DIR_MAX_SIZE {
                return Err(Errno::EFBIG);
            }
            lseek(fd.as_fd(), initial, Whence::SeekSet)?;
            json::set_field(&mut v, filename, hexmem(hash).into())?;
            Ok(hash)
        })()
        .map_err(|e| (e, Some(filename.clone())))?;
        manifest.insert(filename.clone(), hash);
    }
    if !v.is_null() {
        json::set_field(&mut h.json, "blobManifest", v).map_err(|e| (e, None))?;
    }
    h.blob_manifest = manifest;
    Ok(())
}
