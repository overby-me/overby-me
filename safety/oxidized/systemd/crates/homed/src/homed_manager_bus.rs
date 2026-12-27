//! `src/home/homed-manager-bus.c`: `org.freedesktop.home1.Manager`

use std::rc::Rc;

use nix::unistd::unlink;
use sd_basic::errno::{errno_is_resource, strerror};
use sd_basic::fileio::{WriteStringFileFlags as W, write_string_file};
use sd_basic::log::LOG_DEBUG;
use sd_basic::path_util::{filename_is_valid, path_is_absolute, path_is_safe, path_join};
use sd_basic::user_util::{
    getgrgid_malloc, getgrnam_malloc, getpwnam_malloc, getpwuid_malloc, uid_is_valid,
};
use sd_basic::{Errno, log_error_errno, log_info};
use sd_bus::bus_creds::SD_BUS_CREDS_EUID;
use sd_bus::bus_objects::{
    SD_BUS_VTABLE_PROPERTY_EMITS_CHANGE as EMITS_CHANGE, SD_BUS_VTABLE_SENSITIVE as SENSITIVE,
    SD_BUS_VTABLE_UNPRIVILEGED as UNPRIVILEGED, VtableEntry,
};
use sd_bus::names::{
    BUS_ERROR_BAD_SIGNATURE, BUS_ERROR_NO_SUCH_HOME, BUS_ERROR_NO_SUCH_KEY,
    BUS_ERROR_REBALANCE_NOT_NEEDED, BUS_ERROR_UID_IN_USE, BUS_ERROR_UNRECOGNIZED_HOME_FORMAT,
    BUS_ERROR_USER_NAME_EXISTS,
};
use sd_bus::{BusResult, Error, Message, ObjectPath, Vtable};
use sd_daemon_shared::bus_event::bus_emit_properties_changed;
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async;
use sd_event::PRIORITY_IDLE;
use sd_home_shared::{
    BlobFds, SD_HOMED_CREATE_FLAGS_ALL, SecretRecord, UserRecordSignature, user_record_is_supported,
};
use sd_shared::crypto_util::{
    Pkey, dlopen_libcrypto, evp_pkey_eq, openssl_pubkey_from_pem, openssl_pubkey_to_pem,
};
use sd_userdb::UserRecordLoadFlags as L;

use crate::homed_bus::{bus_message_read_home_record, invalid_args};
use crate::homed_home::{
    Home, home_auto_login, home_create, home_free, home_get_state, home_new, home_save_record,
    home_schedule_operation, home_set_current_message, home_shall_suspend, home_unlink_record,
};
use crate::homed_home_bus::*;
use crate::homed_manager::{
    HomeId, Manager, Object, manager_acquire_key_pair, manager_adopt_home,
    manager_augment_record_with_uid, manager_get_home_by_name, manager_schedule_rebalance,
    manager_sign_user_record, manager_verify_user_record,
};
use crate::homed_operation::{Operation, OperationType, operation_new};

const KEY_DIRECTORY: &str = "/var/lib/systemd/home/";

fn property_get_auto_login(m: &mut Manager, _: &Object, reply: &mut Message) -> BusResult {
    let mut l = Vec::new();
    for h in m.homes.values() {
        let path = bus_home_path(h);
        for seat in home_auto_login(h) {
            l.push((h.user_name.clone(), seat, ObjectPath::new(path.clone())));
        }
    }
    Ok(reply.append(&l)?)
}

/// An empty name stands for the user who asks.
fn lookup_user_name(m: &Manager, message: &Message, user_name: &str) -> BusResult<HomeId> {
    if user_name.is_empty() {
        let uid = message.query_sender_creds(SD_BUS_CREDS_EUID)?.euid()?;
        return m.home_by_uid(uid).ok_or_else(|| {
            Error::new(
                BUS_ERROR_NO_SUCH_HOME,
                format!("Client's UID {uid} not managed."),
            )
        });
    }
    manager_get_home_by_name(m, user_name).ok_or_else(|| no_such_home(user_name))
}

fn no_such_home(user_name: &str) -> Error {
    Error::new(
        BUS_ERROR_NO_SUCH_HOME,
        format!("No home for user {user_name} known"),
    )
}

fn read_uid(m: &Manager, message: &Message) -> BusResult<HomeId> {
    let uid: u32 = message.read()?;
    if !uid_is_valid(uid) {
        return Err(invalid_args(format!("UID {uid} is not valid")));
    }
    m.home_by_uid(uid).ok_or_else(|| {
        Error::new(
            BUS_ERROR_NO_SUCH_HOME,
            format!("No home for UID {uid} known"),
        )
    })
}

/// Who asks by UID gets the path with the UID as well.
fn uid_path(h: &Home) -> ObjectPath<'static> {
    ObjectPath::new(format!("/org/freedesktop/home1/home/{}", h.uid))
}

fn method_get_home_by_name(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let h = &m[lookup_user_name(m, message, message.read()?)?];
    let (gid, real_name, home_directory, shell) = unix_record(h);
    Ok(message.reply_method_return(&(
        h.uid,
        home_get_state(h).as_str(),
        gid,
        real_name,
        home_directory,
        shell,
        ObjectPath::new(bus_home_path(h)),
    ))?)
}

fn method_get_home_by_uid(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let h = &m[read_uid(m, message)?];
    let (gid, real_name, home_directory, shell) = unix_record(h);
    Ok(message.reply_method_return(&(
        h.user_name.as_str(),
        home_get_state(h).as_str(),
        gid,
        real_name,
        home_directory,
        shell,
        uid_path(h),
    ))?)
}

fn method_list_homes(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let l: Vec<_> = m
        .homes
        .values()
        .map(|h| {
            let (gid, real_name, home_directory, shell) = unix_record(h);
            (
                h.user_name.as_str(),
                h.uid,
                home_get_state(h).as_str(),
                gid,
                real_name,
                home_directory,
                shell,
                ObjectPath::new(bus_home_path(h)),
            )
        })
        .collect();
    Ok(message.reply_method_return(&(l,))?)
}

fn method_get_user_record_by_name(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let h = &m[lookup_user_name(m, message, message.read()?)?];
    let (json, incomplete) = bus_home_get_record_json(h, Some(message))?;
    Ok(message.reply_method_return(&(json, incomplete, ObjectPath::new(bus_home_path(h))))?)
}

fn method_get_user_record_by_uid(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let h = &m[read_uid(m, message)?];
    let (json, incomplete) = bus_home_get_record_json(h, Some(message))?;
    Ok(message.reply_method_return(&(json, incomplete, uid_path(h)))?)
}

fn generic_home_method(
    m: &mut Manager,
    message: &Message,
    handler: fn(&mut Manager, HomeId, &Message) -> BusResult,
) -> BusResult {
    let h = lookup_user_name(m, message, message.read()?)?;
    handler(m, h, message)
}

fn check_for_conflicts(m: &Manager, name: &str) -> BusResult {
    let refuse = |why: &str| {
        Err(Error::new(
            BUS_ERROR_USER_NAME_EXISTS,
            format!("Specified user name {name} {why}, refusing."),
        ))
    };
    if m.home_by_name(name).is_some() {
        return refuse("exists already");
    }
    match getpwnam_malloc(name) {
        Ok(_) => return refuse("exists in the NSS user database"),
        Err(Errno::ESRCH) => {}
        Err(e) => return Err(e.into()),
    }
    match getgrnam_malloc(name) {
        Ok(_) => refuse("conflicts with an NSS group by the same name"),
        Err(Errno::ESRCH) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Makes a home of the record. It is signed if it was not before, and gets a UID if it has none.
fn validate_and_allocate_home(
    m: &mut Manager,
    mut hr: SecretRecord,
    blobs: Option<&BlobFds>,
) -> BusResult<HomeId> {
    user_record_is_supported(&hr)?;

    let user_name = hr.user_name.clone().unwrap_or_default();
    check_for_conflicts(m, &user_name)?;
    if hr.realm.is_some() {
        check_for_conflicts(m, hr.user_name_and_realm().unwrap_or_default())?;
    }
    for a in &hr.aliases {
        check_for_conflicts(m, a)?;
        if let Some(realm) = &hr.realm {
            check_for_conflicts(m, &format!("{a}@{realm}"))?;
        }
    }

    if let Some(blobs) = blobs {
        ensure_blob_manifest(&mut hr, blobs)?;
    }

    let signed_locally = match manager_verify_user_record(m, &hr) {
        Ok(UserRecordSignature::Unsigned) => {
            hr = manager_sign_user_record(m, &hr)?.into();
            true
        }
        Ok(UserRecordSignature::SignedExclusive) => true,
        Ok(UserRecordSignature::Signed | UserRecordSignature::Foreign) => false,
        Err(Errno::ENOKEY) => {
            return Err(Error::new(
                BUS_ERROR_BAD_SIGNATURE,
                format!(
                    "Specified user record for {user_name} is signed by a key we don't recognize, refusing."
                ),
            ));
        }
        Err(e) => {
            return Err(Error::from_errno(
                e,
                format!(
                    "Failed to validate signature for '{user_name}': {}",
                    strerror(e)
                ),
            ));
        }
    };

    if uid_is_valid(hr.uid) {
        let uid = hr.uid;
        let refuse = |by: String| {
            Err(Error::new(
                BUS_ERROR_UID_IN_USE,
                format!("Specified UID {uid} already in use {by}, refusing."),
            ))
        };
        if let Some(other) = m.home_by_uid(uid) {
            return refuse(format!("by home {}", m[other].user_name));
        }
        match getpwuid_malloc(uid) {
            Ok(pw) => return refuse(format!("by NSS user {}", pw.name)),
            Err(Errno::ESRCH) => {}
            Err(e) => return Err(e.into()),
        }
        match getgrgid_malloc(uid) {
            Ok(gr) => return refuse(format!("as GID by NSS group {}", gr.name)),
            Err(Errno::ESRCH) => {}
            Err(e) => return Err(e.into()),
        }
    } else {
        manager_augment_record_with_uid(m, &mut hr).map_err(|e| {
            Error::from_errno(
                e,
                format!("Failed to acquire UID for '{user_name}': {}", strerror(e)),
            )
        })?;
    }

    let h = home_new(m, &hr, None)?;
    m[h].signed_locally = Some(signed_locally);
    Ok(h)
}

const CREATE_HOME: &str = "org.freedesktop.home1.create-home";
const MANAGE_SIGNING_KEYS: &str = "org.freedesktop.home1.manage-signing-keys";

fn method_register_home(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let hr = bus_message_read_home_record(message, L::EXTRACT_EMBEDDED | L::PERMISSIVE)?;
    if !bus_verify_polkit_async(m, message, CREATE_HOME, &[])? {
        return Ok(());
    }
    let h = validate_and_allocate_home(m, hr, None)?;
    if let Err(e) = home_save_record(&m[h]) {
        home_free(m, h);
        return Err(e.into());
    }
    Ok(message.reply_method_return(&())?)
}

fn method_adopt_home(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let (image_path, flags): (&str, u64) = message.read_args()?;
    if !path_is_absolute(image_path) || !path_is_safe(image_path) {
        return Err(invalid_args(format!(
            "Specified path is not absolute or not valid: {image_path}"
        )));
    }
    if flags != 0 {
        return Err(invalid_args("Flags field must be zero."));
    }
    if !bus_verify_polkit_async(m, message, CREATE_HOME, &[])? {
        return Ok(());
    }
    manager_adopt_home(m, image_path).map_err(|e| match e {
        Errno::EMEDIUMTYPE => Error::new(
            BUS_ERROR_UNRECOGNIZED_HOME_FORMAT,
            format!("Unrecognized format of home directory: {image_path}"),
        ),
        e => e.into(),
    })?;
    Ok(message.reply_method_return(&())?)
}

fn method_create_home(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let hr = bus_message_read_home_record(message, UPDATE_LOAD_FLAGS)?;
    let (blobs, flags) = read_blobs_and_flags(message)?;
    if flags & !SD_HOMED_CREATE_FLAGS_ALL != 0 {
        return Err(invalid_args("Invalid flags provided."));
    }
    if !bus_verify_polkit_async(m, message, CREATE_HOME, &[])? {
        return Ok(());
    }

    let h = validate_and_allocate_home(m, hr.clone(), blobs.as_ref())?;
    if let Err(f) = home_create(m, h, &hr, blobs.as_ref(), flags) {
        let _ = home_unlink_record(&m[h]);
        home_free(m, h);
        return Err(f.into());
    }
    m[h].unregister_on_failure = true;
    Ok(home_set_current_message(&mut m[h], message, flags)?)
}

fn method_update_home(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let hr = bus_message_read_home_record(message, UPDATE_LOAD_FLAGS | L::PERMISSIVE)?;
    let (blobs, flags) = read_blobs_and_flags(message)?;
    let user_name = hr.user_name.as_deref().unwrap_or_default();
    let h = m
        .home_by_name(user_name)
        .ok_or_else(|| no_such_home(user_name))?;
    bus_home_update_record(m, h, message, hr, blobs.as_ref(), flags)
}

/// Enqueues one operation for several homes. The caller gets the reply when the last of them is done with it, or now
/// if there are none.
fn schedule_for_all(
    m: &mut Manager,
    message: &Message,
    kind: OperationType,
    what: &str,
    candidate: fn(&Home) -> bool,
) -> BusResult {
    let homes: Vec<HomeId> = m
        .homes
        .iter()
        .filter(|(_, h)| candidate(h))
        .map(|(id, _)| *id)
        .collect();
    if homes.is_empty() {
        return Ok(message.reply_method_return(&())?);
    }
    let o: Rc<Operation> = Rc::new(operation_new(kind, Some(message)));
    for h in homes {
        log_info!("Automatically {what} home of user {}.", m[h].user_name);
        home_schedule_operation(m, h, Some(o.clone()))?;
    }
    Ok(())
}

/// Called by logind before the system is suspended.
fn method_lock_all_homes(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    schedule_for_all(
        m,
        message,
        OperationType::LockAll,
        "locking",
        home_shall_suspend,
    )
}

/// Called when systemd-homed-activate.service is stopped, i.e. before the system goes down. Not when we are, since we may
/// be restarted while homes are in use.
fn method_deactivate_all_homes(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    schedule_for_all(
        m,
        message,
        OperationType::DeactivateAll,
        "deactivating",
        |_| true,
    )
}

fn method_rebalance(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    if !manager_schedule_rebalance(m, true)? {
        return Err(Error::new(
            BUS_ERROR_REBALANCE_NOT_NEEDED,
            "No home directories need rebalancing.",
        ));
    }
    // Replied to when that is done.
    m.rebalance_queued_method_calls.push(message.clone());
    Ok(())
}

fn pem(pkey: &Pkey) -> BusResult<String> {
    Ok(openssl_pubkey_to_pem(pkey)
        .map_err(|e| log_error_errno!(e, "Failed to convert public key to PEM"))?)
}

fn method_list_signing_keys(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let mut l = vec![(
        "local.public".to_owned(),
        pem(manager_acquire_key_pair(m)?)?,
        0u64,
    )];
    for (name, pkey) in &m.public_keys {
        l.push((name.clone(), pem(pkey)?, 0));
    }
    Ok(message.reply_method_return(&(l,))?)
}

fn method_get_signing_key(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let name: &str = message.read()?;
    let text = pem(manager_acquire_key_pair(m)?)?;
    let text = if name == "local.public" {
        text
    } else {
        pem(m.public_keys.get(name).ok_or_else(|| {
            Error::new(BUS_ERROR_NO_SUCH_KEY, format!("No key with name: {name}"))
        })?)?
    };
    Ok(message.reply_method_return(&(text, 0u64))?)
}

fn valid_public_key_name(name: &str) -> bool {
    filename_is_valid(name) && name.strip_suffix(".public").is_some_and(|e| !e.is_empty())
}

fn check_public_key_name(name: &str, flags: u64, what: &str) -> BusResult {
    if flags != 0 {
        return Err(invalid_args("Flags parameter must be zero."));
    }
    if !valid_public_key_name(name) {
        return Err(invalid_args(format!("Public key name not valid: {name}")));
    }
    if name == "local.public" {
        return Err(invalid_args(format!("Refusing to {what}.")));
    }
    Ok(())
}

fn method_add_signing_key(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let (name, text, flags): (&str, &str, u64) = message.read_args()?;
    check_public_key_name(name, flags, "write local public key")?;
    if m.public_keys.contains_key(name) {
        return Err(invalid_args(format!(
            "Public key name already exists: {name}"
        )));
    }
    if !bus_verify_polkit_async(m, message, MANAGE_SIGNING_KEYS, &[])? {
        return Ok(());
    }

    // A missing library is no fault of the key, which any error below is.
    dlopen_libcrypto(LOG_DEBUG)?;
    let pkey = openssl_pubkey_from_pem(text.as_bytes()).map_err(|e| {
        if errno_is_resource(e) {
            e.into()
        } else {
            invalid_args(format!("Public key invalid: {name}"))
        }
    })?;
    let local = evp_pkey_eq(manager_acquire_key_pair(m)?, &pkey);
    if local || m.public_keys.values().any(|k| evp_pkey_eq(k, &pkey)) {
        return Err(invalid_args(format!("Public key already exists: {name}")));
    }

    let path = path_join(&[KEY_DIRECTORY, name]);
    write_string_file(
        &path,
        &pem(&pkey)?,
        W::CREATE | W::ATOMIC | W::MKDIR_0755 | W::MODE_0444,
    )
    .map_err(|e| log_error_errno!(e, "Failed to write public key PEM to '{path}'"))?;
    m.public_keys.insert(name.to_owned(), pkey);
    Ok(message.reply_method_return(&())?)
}

fn method_remove_signing_key(m: &mut Manager, _: &Object, message: &Message) -> BusResult {
    let (name, flags): (&str, u64) = message.read_args()?;
    check_public_key_name(name, flags, "remove local key")?;
    if !m.public_keys.contains_key(name) {
        return Err(invalid_args(format!(
            "Public key name does not exist: {name}"
        )));
    }
    if !bus_verify_polkit_async(m, message, MANAGE_SIGNING_KEYS, &[])? {
        return Ok(());
    }
    let path = path_join(&[KEY_DIRECTORY, name]);
    unlink(path.as_str()).map_err(|e| log_error_errno!(e, "Failed to remove '{path}'"))?;
    m.public_keys.shift_remove(name);
    Ok(message.reply_method_return(&())?)
}

macro_rules! home_method {
    ($name:literal, $args:expr, $result:expr, $handler:ident, $flags:expr) => {
        Vtable::method(
            $name,
            $args,
            $result,
            |m, _, message| generic_home_method(m, message, $handler),
            $flags,
        )
    };
}

const NAME: &[(&str, &str)] = &[("s", "user_name")];
const NAME_AND_SECRET: &[(&str, &str)] = &[("s", "user_name"), ("s", "secret")];
const NAME_AND_PLEASE_SUSPEND: &[(&str, &str)] = &[("s", "user_name"), ("b", "please_suspend")];
const RECORD: &[(&str, &str)] = &[("s", "user_record")];
const RECORD_EX: &[(&str, &str)] = &[("s", "user_record"), ("a{sh}", "blobs"), ("t", "flags")];
const RECORD_RESULT: &[(&str, &str)] =
    &[("s", "user_record"), ("b", "incomplete"), ("o", "bus_path")];
const SEND_FD: &[(&str, &str)] = &[("h", "send_fd")];

const MANAGER_ENTRIES: &[VtableEntry<Manager, Object>] = &[
    Vtable::property("AutoLogin", "a(sso)", property_get_auto_login, EMITS_CHANGE),
    Vtable::method(
        "GetHomeByName",
        NAME,
        &[
            ("u", "uid"),
            ("s", "home_state"),
            ("u", "gid"),
            ("s", "real_name"),
            ("s", "home_directory"),
            ("s", "shell"),
            ("o", "bus_path"),
        ],
        method_get_home_by_name,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "GetHomeByUID",
        &[("u", "uid")],
        &[
            ("s", "user_name"),
            ("s", "home_state"),
            ("u", "gid"),
            ("s", "real_name"),
            ("s", "home_directory"),
            ("s", "shell"),
            ("o", "bus_path"),
        ],
        method_get_home_by_uid,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "GetUserRecordByName",
        NAME,
        RECORD_RESULT,
        method_get_user_record_by_name,
        UNPRIVILEGED | SENSITIVE,
    ),
    Vtable::method(
        "GetUserRecordByUID",
        &[("u", "uid")],
        RECORD_RESULT,
        method_get_user_record_by_uid,
        UNPRIVILEGED | SENSITIVE,
    ),
    Vtable::method(
        "ListHomes",
        &[],
        &[("a(susussso)", "home_areas")],
        method_list_homes,
        UNPRIVILEGED,
    ),
    // These do something at once, and fail if there is already something going on.
    home_method!(
        "ActivateHome",
        NAME_AND_SECRET,
        &[],
        bus_home_method_activate,
        UNPRIVILEGED | SENSITIVE
    ),
    home_method!(
        "ActivateHomeIfReferenced",
        NAME_AND_SECRET,
        &[],
        bus_home_method_activate,
        UNPRIVILEGED | SENSITIVE
    ),
    home_method!("DeactivateHome", NAME, &[], bus_home_method_deactivate, 0),
    Vtable::method(
        "RegisterHome",
        RECORD,
        &[],
        method_register_home,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "AdoptHome",
        &[("s", "image_path"), ("t", "flags")],
        &[],
        method_adopt_home,
        UNPRIVILEGED,
    ),
    home_method!(
        "UnregisterHome",
        NAME,
        &[],
        bus_home_method_unregister,
        UNPRIVILEGED
    ),
    Vtable::method(
        "CreateHome",
        RECORD,
        &[],
        method_create_home,
        UNPRIVILEGED | SENSITIVE,
    ),
    Vtable::method(
        "CreateHomeEx",
        RECORD_EX,
        &[],
        method_create_home,
        UNPRIVILEGED | SENSITIVE,
    ),
    home_method!(
        "RealizeHome",
        NAME_AND_SECRET,
        &[],
        bus_home_method_realize,
        UNPRIVILEGED | SENSITIVE
    ),
    home_method!(
        "RemoveHome",
        NAME,
        &[],
        bus_home_method_remove,
        UNPRIVILEGED
    ),
    home_method!(
        "FixateHome",
        NAME_AND_SECRET,
        &[],
        bus_home_method_fixate,
        SENSITIVE
    ),
    home_method!(
        "AuthenticateHome",
        NAME_AND_SECRET,
        &[],
        bus_home_method_authenticate,
        UNPRIVILEGED | SENSITIVE
    ),
    Vtable::method(
        "UpdateHome",
        RECORD,
        &[],
        method_update_home,
        UNPRIVILEGED | SENSITIVE,
    ),
    Vtable::method(
        "UpdateHomeEx",
        RECORD_EX,
        &[],
        method_update_home,
        UNPRIVILEGED | SENSITIVE,
    ),
    home_method!(
        "ResizeHome",
        &[("s", "user_name"), ("t", "size"), ("s", "secret")],
        &[],
        bus_home_method_resize,
        UNPRIVILEGED | SENSITIVE
    ),
    home_method!(
        "ChangePasswordHome",
        &[("s", "user_name"), ("s", "new_secret"), ("s", "old_secret")],
        &[],
        bus_home_method_change_password,
        UNPRIVILEGED | SENSITIVE
    ),
    home_method!("LockHome", NAME, &[], bus_home_method_lock, 0),
    home_method!(
        "UnlockHome",
        NAME_AND_SECRET,
        &[],
        bus_home_method_unlock,
        SENSITIVE
    ),
    // These count references, and queue the request if there is already something going on. AcquireHome() does whatever is
    // needed to make the home accessible and checks the password in any case. RefHome() wants an active home.
    home_method!(
        "AcquireHome",
        &[("s", "user_name"), ("s", "secret"), ("b", "please_suspend")],
        SEND_FD,
        bus_home_method_acquire,
        UNPRIVILEGED | SENSITIVE
    ),
    home_method!(
        "RefHome",
        NAME_AND_PLEASE_SUSPEND,
        SEND_FD,
        bus_home_method_ref,
        0
    ),
    home_method!(
        "RefHomeUnrestricted",
        NAME_AND_PLEASE_SUSPEND,
        SEND_FD,
        bus_home_method_ref,
        0
    ),
    home_method!("ReleaseHome", NAME, &[], bus_home_method_release, 0),
    Vtable::method(
        "ListSigningKeys",
        &[],
        &[("a(sst)", "keys")],
        method_list_signing_keys,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "GetSigningKey",
        &[("s", "name")],
        &[("s", "der"), ("t", "flags")],
        method_get_signing_key,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "AddSigningKey",
        &[("s", "name"), ("s", "pem"), ("t", "flags")],
        &[],
        method_add_signing_key,
        UNPRIVILEGED,
    ),
    Vtable::method(
        "RemoveSigningKey",
        &[("s", "name"), ("t", "flags")],
        &[],
        method_remove_signing_key,
        UNPRIVILEGED,
    ),
    Vtable::method("LockAllHomes", &[], &[], method_lock_all_homes, 0),
    Vtable::method(
        "DeactivateAllHomes",
        &[],
        &[],
        method_deactivate_all_homes,
        0,
    ),
    Vtable::method("Rebalance", &[], &[], method_rebalance, 0),
];

static MANAGER_VTABLE: Vtable<Manager, Object> = Vtable::new(0, MANAGER_ENTRIES);

pub const MANAGER_OBJECT: BusObjectImplementation<Manager, Object> = BusObjectImplementation {
    vtables: &[&MANAGER_VTABLE],
    children: &[HOME_OBJECT],
    ..BusObjectImplementation::new("/org/freedesktop/home1", "org.freedesktop.home1.Manager")
};

fn on_deferred_auto_login(m: &mut Manager) {
    let mut source = m.deferred_auto_login_event_source.take();
    m.daemon.event.drop_source(&mut source);
    if let Some(bus) = m.bus.clone() {
        bus_emit_properties_changed(
            m,
            &bus,
            "/org/freedesktop/home1",
            "org.freedesktop.home1.Manager",
            &["AutoLogin"],
        );
    }
}

pub fn bus_manager_emit_auto_login_changed(m: &mut Manager) {
    if m.deferred_auto_login_event_source.is_some() {
        return;
    }
    m.deferred_auto_login_event_source = m.add_deferred(
        "deferred-auto-login",
        "auto login",
        PRIORITY_IDLE + 10,
        Rc::new(|m: &mut Manager, _, _| {
            on_deferred_auto_login(m);
            Ok(())
        }),
    );
}
