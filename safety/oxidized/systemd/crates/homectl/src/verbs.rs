//! The verbs about homes.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use sd_basic::ask_password_api::{AskPasswordFlags, Passwords};
use sd_basic::env_util::getenv_bool;
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::percent_util::parse_permyriad;
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, execvp_safe, pidref_safe_fork,
    pidref_wait_for_terminate_and_check,
};
use sd_basic::time::{USEC_PER_SEC, now, usec_add, usleep_safe};
use sd_basic::user_util::{
    ValidUserFlags, get_shell, getusername_malloc, parse_uid, valid_user_group_name,
};
use sd_basic::{
    Errno, Result, log_error_errno, log_error_errno_field, log_info, log_notice, log_warning_errno,
};
use sd_bus::names::{
    BUS_ERROR_BAD_PASSWORD_AND_NO_TOKEN, BUS_ERROR_HOME_BUSY, BUS_ERROR_LOW_PASSWORD_QUALITY,
    BUS_ERROR_REBALANCE_NOT_NEEDED,
};
use sd_bus::{Bus, BusResult, Error, Message, ObjectPath};
use sd_bus_shared::bus_locator::bus_call_method;
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_home_shared::{
    HOME_RETRY_DEACTIVATE_USEC, SD_HOMED_UPDATE_OFFLINE, SecretRecord, bus_message_append_secret,
    erase_string, split_user_name_realm, user_record_check_password_quality,
    user_record_make_hashed_password, user_record_merge_secret,
    user_record_set_fido2_user_presence_permitted,
    user_record_set_fido2_user_verification_permitted,
    user_record_set_pkcs11_protected_authentication_path_permitted,
};
use sd_shared::format_table::{Cell, CellData, Table};
use sd_shared::log_error_synthetic;
use sd_shared::pager::pager_open;
use sd_userdb::user_record_show::user_record_state_color;
use sd_userdb::{UserRecord, UserRecordLoadFlags as L};
use sd_varlink::json::{self, FormatFlags, ParseFlags, Value};

use crate::homectl_recovery_key::{recovery_key_file_write, show_recovery_key};
use crate::options::parse_disk_size;
use crate::record::{
    Blobs, acquire_merged_blob_dir, acquire_new_home_record, acquire_updated_home_record,
    bus_message_append_blobs, dump_home_record, parse_object_file,
};
use crate::secrets::{
    acquire_existing_password, acquire_new_password, acquire_passed_secrets,
    handle_generic_user_record_error,
};
use crate::{Context, failed, gather};

fn na(s: &str) -> &str {
    if s.is_empty() { "n/a" } else { s }
}

/// Prints a table sorted by its first column, and how many rows it has.
pub fn print_list(c: &Context, table: &mut Table, what: &str) -> Result<i32> {
    let json = c.json_format_flags.enabled();
    if !table.is_empty() || json {
        table.set_sort(&[0]);
        table.print_with_pager(c.json_format_flags, c.pager_flags, c.legend)?;
    }
    if c.legend && !json {
        if table.is_empty() {
            println!("No {what}.");
        } else {
            println!("\n{} {what} listed.", table.rows() - 1);
        }
    }
    Ok(0)
}

pub fn verb_list_homes(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    let reply = bus_call_method(&bus, &c.bus_mgr(), "ListHomes", &())
        .map_err(|e| failed(&e, "Failed to list homes"))?;

    let mut table = Table::new(&["name", "uid", "gid", "state", "realname", "home", "shell"]);
    type Home<'a> = (
        &'a str,
        u32,
        &'a str,
        u32,
        &'a str,
        &'a str,
        &'a str,
        ObjectPath<'a>,
    );
    for (name, uid, state, gid, realname, home, shell, _) in
        reply.read::<Vec<Home>>().map_err(bus_log_parse_error)?
    {
        let mut state_cell = Cell::string(state);
        if let Some(color) = user_record_state_color(state) {
            state_cell = state_cell.color(color);
        }
        table.add_many([
            Cell::string(name),
            Cell::new(CellData::Uid(uid)),
            Cell::new(CellData::Gid(gid)),
            state_cell,
            Cell::string(na(realname)),
            Cell::string(home),
            Cell::string(na(shell)),
        ]);
    }
    print_list(c, &mut table, "home areas")
}

/// Parses the reply of GetUserRecordByName() and GetUserRecordByUID(). The flag is whether parts are missing.
pub fn read_user_record(reply: &Message) -> Result<(UserRecord, bool)> {
    let (text, incomplete, _) = reply
        .read_args::<(&str, bool, ObjectPath)>()
        .map_err(bus_log_parse_error)?;
    let v = json::parse(text, ParseFlags::MUST_BE_OBJECT)
        .map_err(|e| log_error_errno!(e.errno, "Failed to parse JSON identity"))?;
    let hr = UserRecord::load(&v, L::LOAD_REFUSE_SECRET | L::LOG | L::PERMISSIVE)?;
    Ok((hr, incomplete))
}

fn inspect_home(c: &Context, bus: &Bus, name: &str) -> Result<i32> {
    let reply = match parse_uid(name) {
        Ok(uid) => bus_call_method(bus, &c.bus_mgr(), "GetUserRecordByUID", &(uid,)),
        Err(_) => bus_call_method(bus, &c.bus_mgr(), "GetUserRecordByName", &(name,)),
    }
    .map_err(|e| failed(&e, "Failed to inspect home"))?;

    let (mut hr, incomplete) = read_user_record(&reply)?;
    hr.incomplete = incomplete;
    dump_home_record(c, &hr);
    Ok(0)
}

pub fn verb_inspect_homes(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    pager_open(c.pager_flags);
    if args.len() < 2 {
        return inspect_home(c, &bus, &getusername_malloc());
    }
    let mut r = Ok(0);
    for arg in &args[1..] {
        gather(&mut r, inspect_home(c, &bus, arg));
    }
    r
}

fn finalize_recovery_key(recovery_key: Option<&Passwords>, recovery_key_file: Option<&str>) {
    let Some(recovery_key) = recovery_key.and_then(|k| k.first()) else {
        return;
    };
    if let Some(file) = recovery_key_file
        && let Err(e) = recovery_key_file_write(file, recovery_key)
    {
        log_warning_errno!(e, "Failed to write recovery key file '{file}', ignoring");
    }
    show_recovery_key(recovery_key);
}

fn dump_dry_run(hr: &UserRecord) {
    let flags = FormatFlags::COLOR_AUTO | FormatFlags::PRETTY_AUTO | FormatFlags::NEWLINE;
    let _ = json::dump(Some(&hr.json), flags, &mut std::io::stderr());
}

/// Calls a method that takes the record, blobs and flags.
fn call_with_record(
    c: &Context,
    bus: &Bus,
    member: &str,
    hr: &UserRecord,
    blobs: &Blobs,
    flags: u64,
) -> Result<BusResult<Message>> {
    let mut formatted = json::format(&hr.json, FormatFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to format user record"))?;
    let r = c.slow_call(bus, member, |m| {
        m.sensitive();
        m.append(formatted.as_str())?;
        bus_message_append_blobs(m, blobs)?;
        m.append(&flags)
    });
    erase_string(&mut formatted);
    r
}

fn user_name(hr: &UserRecord) -> String {
    hr.user_name.clone().unwrap_or_default()
}

pub fn create_home_common(
    c: &Context,
    input: Option<&Value>,
    show_enforce_password_policy_hint: bool,
) -> Result<i32> {
    let (mut hr, recovery_key) = acquire_new_home_record(c, input)?;
    let name = user_name(&hr);
    let blobs = acquire_merged_blob_dir(c, &hr, false)?;

    // Besides the recovery key the record should have the password in plain text.
    if hr.password.len() <= usize::from(c.recovery_key) {
        if hr.hashed_password.is_empty() {
            let new_password = acquire_new_password(&name, &mut hr, true)?;
            user_record_make_hashed_password(&mut hr, &new_password, false)
                .map_err(|e| log_error_errno!(e, "Failed to hash password"))?;
        } else {
            let flags = AskPasswordFlags::ACCEPT_CACHED | AskPasswordFlags::PUSH_CACHE;
            acquire_existing_password(&name, &mut hr, false, flags)?;
        }
    }

    // Homed does not refuse a bad password in this case, so at least mention it.
    if hr.enforce_password_policy == Some(false)
        && let Err(e) = user_record_check_password_quality(&hr, &hr)
    {
        sd_basic::log_warning_errno_field!(
            e,
            "Specified password does not pass quality checks ({}), proceeding anyway.",
            e.bus_error_message()
        );
    }

    if c.dry_run {
        dump_dry_run(&hr);
        finalize_recovery_key(recovery_key.as_ref(), None);
        return Ok(0);
    }

    let bus = c.acquire_bus()?;
    c.open_agent();
    loop {
        match call_with_record(c, &bus, "CreateHomeEx", &hr, &blobs, 0)? {
            Ok(_) => break,
            Err(e) if e.has_name(BUS_ERROR_LOW_PASSWORD_QUALITY) => {
                log_error_errno_field!(e, "{}", e.bus_error_message());
                if show_enforce_password_policy_hint {
                    log_info!(
                        "(Use --enforce-password-policy=no to turn off password quality checks for this account.)"
                    );
                }
                let new_password = acquire_new_password(&name, &mut hr, false)?;
                user_record_make_hashed_password(&mut hr, &new_password, false)
                    .map_err(|e| log_error_errno!(e, "Failed to hash passwords"))?;
            }
            Err(e) => handle_generic_user_record_error(&name, &mut hr, &e, false)?,
        }
    }

    finalize_recovery_key(recovery_key.as_ref(), c.recovery_key_file.as_deref());
    Ok(0)
}

pub fn verb_create_home(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    if let Some(name) = args.get(1) {
        let (user, realm) = if valid_user_group_name(name, ValidUserFlags::empty()) {
            (name.clone(), None)
        } else if let Ok(split) = split_user_name_realm(name) {
            split
        } else {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "User name '{name}' is not valid."
            ));
        };
        if let Some(realm) = realm {
            json::set_field(&mut c.identity_extra, "realm", realm.into())
                .map_err(|e| log_error_errno!(e, "Failed to set realm field"))?;
        }
        json::set_field(&mut c.identity_extra, "userName", user.into())
            .map_err(|e| log_error_errno!(e, "Failed to set userName field"))?;
    } else if c.identity.is_none() {
        return Err(log_error_synthetic!(Errno::EINVAL, "User name required."));
    }
    create_home_common(c, None, true)
}

/// With several operations one after the other, each asks for permission again, so that the user is told
/// what is wanted every time.
fn home_record_reset_human_interaction_permission(hr: &mut UserRecord) -> Result {
    user_record_set_pkcs11_protected_authentication_path_permitted(hr, None).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to reset PKCS#11 protected authentication path permission flag"
        )
    })?;
    user_record_set_fido2_user_presence_permitted(hr, None)
        .map_err(|e| log_error_errno!(e, "Failed to reset FIDO2 user presence permission flag"))?;
    user_record_set_fido2_user_verification_permitted(hr, None)
        .map_err(|e| log_error_errno!(e, "Failed to reset FIDO2 user verification permission flag"))
}

/// Without a token a password is not enough to change passwords, as all keys are needed for that.
fn token_not_inserted(e: &Error) -> Errno {
    log_error_errno_field!(e.errno(), "Security token not inserted, refusing.")
}

pub fn verb_update_home(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let username = match args.get(1) {
        Some(name) => Some(name.clone()),
        None if c.identity.is_none() => Some(getusername_malloc()),
        None => None,
    };
    let and_change_password = !c.pkcs11_token_uri.is_empty() || !c.fido2_device.is_empty();
    let and_resize = c.disk_size != u64::MAX || c.disk_size_relative != u64::MAX;

    let bus = c.acquire_bus()?;
    c.open_agent();

    let (mut hr, recovery_key) = acquire_updated_home_record(c, &bus, username.as_deref())?;
    let name = user_name(&hr);
    let secret = acquire_passed_secrets(username.as_deref().unwrap_or(&name))?;
    user_record_merge_secret(&mut hr, &secret)?;
    let blobs = acquire_merged_blob_dir(c, &hr, true)?;

    if c.dry_run {
        dump_dry_run(&hr);
        finalize_recovery_key(recovery_key.as_ref(), None);
        return Ok(0);
    }

    // Being asked for authentication several times is confusing without an explanation.
    if and_resize || and_change_password {
        log_info!("Updating home directory.");
    }

    let retry = |hr: &mut UserRecord, e: &Error| {
        if and_change_password && e.has_name(BUS_ERROR_BAD_PASSWORD_AND_NO_TOKEN) {
            return Err(token_not_inserted(e));
        }
        handle_generic_user_record_error(&name, hr, e, false)
    };

    let flags = if c.offline {
        SD_HOMED_UPDATE_OFFLINE
    } else {
        0
    };
    loop {
        match call_with_record(c, &bus, "UpdateHomeEx", &hr, &blobs, flags)? {
            Ok(_) => break,
            Err(e) => retry(&mut hr, &e)?,
        }
    }

    finalize_recovery_key(recovery_key.as_ref(), c.recovery_key_file.as_deref());

    if and_resize {
        log_info!("Resizing home.");
        let _ = home_record_reset_human_interaction_permission(&mut hr);
        // This size means that the one of the record is brought to the storage.
        while let Err(e) = c.slow_call(&bus, "ResizeHome", |m| {
            m.append_args(&(name.as_str(), u64::MAX))?;
            bus_message_append_secret(m, &hr)
        })? {
            retry(&mut hr, &e)?;
        }
    }

    if and_change_password {
        log_info!("Synchronizing passwords and encryption keys.");
        let _ = home_record_reset_human_interaction_permission(&mut hr);
        // Likewise, without a new secret the passwords of the record are brought to the storage.
        while let Err(e) = c.slow_call(&bus, "ChangePasswordHome", |m| {
            m.append_args(&(name.as_str(), "{}"))?;
            bus_message_append_secret(m, &hr)
        })? {
            retry(&mut hr, &e)?;
        }
    }
    Ok(0)
}

pub fn verb_passwd_home(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    if !c.pkcs11_token_uri.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "To change the PKCS#11 security token use 'homectl update --pkcs11-token-uri={}'.",
            glyph(Glyph::Ellipsis)
        ));
    }
    if !c.fido2_device.is_empty() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "To change the FIDO2 security token use 'homectl update --fido2-device={}'.",
            glyph(Glyph::Ellipsis)
        ));
    }
    if c.identity_properties_specified() {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "The 'passwd' verb does not permit changing other record properties at the same time."
        ));
    }
    let username = args.get(1).cloned().unwrap_or_else(getusername_malloc);

    let bus = c.acquire_bus()?;
    c.open_agent();

    let mut old_secret = acquire_passed_secrets(&username)?;
    let mut new_secret = SecretRecord::from(UserRecord::new());
    acquire_new_password(&username, &mut new_secret, true)?;

    loop {
        let r = c.slow_call(&bus, "ChangePasswordHome", |m| {
            m.append(username.as_str())?;
            bus_message_append_secret(m, &new_secret)?;
            bus_message_append_secret(m, &old_secret)
        })?;
        match r {
            Ok(_) => return Ok(0),
            Err(e) if e.has_name(BUS_ERROR_LOW_PASSWORD_QUALITY) => {
                log_error_errno_field!(e, "{}", e.bus_error_message());
                acquire_new_password(&username, &mut new_secret, false)?;
            }
            Err(e) if e.has_name(BUS_ERROR_BAD_PASSWORD_AND_NO_TOKEN) => {
                return Err(token_not_inserted(&e));
            }
            Err(e) => handle_generic_user_record_error(&username, &mut old_secret, &e, true)?,
        }
    }
}

/// Calls a method until homed has all secrets it wants, or nobody has them. `args` puts together what
/// comes before and after them.
pub fn call_with_secret(
    c: &Context,
    bus: &Bus,
    member: &str,
    name: &str,
    secret: &mut UserRecord,
    args: impl Fn(&mut Message, &UserRecord) -> Result,
) -> Result<Message> {
    loop {
        match c.slow_call(bus, member, |m| args(m, secret))? {
            Ok(reply) => return Ok(reply),
            Err(e) => handle_generic_user_record_error(name, secret, &e, false)?,
        }
    }
}

/// For the methods that take nothing but the name and the secrets.
fn call_with_name_and_secret(c: &Context, bus: &Bus, member: &str, name: &str) -> Result<i32> {
    let mut secret = acquire_passed_secrets(name)?;
    call_with_secret(c, bus, member, name, &mut secret, |m, secret| {
        m.append(name)?;
        bus_message_append_secret(m, secret)
    })
    .map(|_| 0)
}

pub fn verb_resize_home(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    c.open_agent();

    let size = args.get(2);
    if c.disk_size_relative != u64::MAX || size.is_some_and(|s| parse_permyriad(s).is_ok()) {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Relative disk size specification currently not supported when resizing."
        ));
    }
    let mut ds = size.map_or(Ok(u64::MAX), |s| parse_disk_size(s))?;
    if c.disk_size != u64::MAX {
        if ds != u64::MAX && ds != c.disk_size {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Disk size specified twice and doesn't match, refusing."
            ));
        }
        ds = c.disk_size;
    }

    let name = args[1].as_str();
    let mut secret = acquire_passed_secrets(name)?;
    call_with_secret(c, &bus, "ResizeHome", name, &mut secret, |m, secret| {
        m.append_args(&(name, ds))?;
        bus_message_append_secret(m, secret)
    })
    .map(|_| 0)
}

/// Calls a method with each of the names, and logs what fails.
fn call_for_each(
    c: &Context,
    bus: &Bus,
    member: &str,
    names: &[String],
    what: &str,
) -> Result<i32> {
    let mut ret = Ok(0);
    for name in names {
        if let Err(e) = c.slow_call(bus, member, |m| m.append(name.as_str()))? {
            gather(&mut ret, Err(failed(&e, what)));
        }
    }
    ret
}

pub fn verb_remove_home(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    c.open_agent();
    call_for_each(c, &bus, "RemoveHome", &args[1..], "Failed to remove home")
}

pub fn verb_activate_home(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    let mut ret = Ok(0);
    for name in &args[1..] {
        gather(
            &mut ret,
            call_with_name_and_secret(c, &bus, "ActivateHome", name),
        );
    }
    ret
}

pub fn verb_deactivate_home(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    let mut ret = Ok(0);
    for name in &args[1..] {
        // The directory may be busy for a moment after whatever came before. Homed tries again on its own
        // after a while, so try for twice as long here before giving up.
        let end = usec_add(now(libc::CLOCK_MONOTONIC), 2 * HOME_RETRY_DEACTIVATE_USEC);
        while let Err(e) = c.slow_call(&bus, "DeactivateHome", |m| m.append(name.as_str()))? {
            if e.has_name(BUS_ERROR_HOME_BUSY) && now(libc::CLOCK_MONOTONIC) < end {
                log_info!("Home of user {name} is currently busy, retrying deactivation.");
                let _ = usleep_safe(USEC_PER_SEC);
                continue;
            }
            gather(&mut ret, Err(failed(&e, "Failed to deactivate user home")));
            break;
        }
    }
    ret
}

pub fn verb_deactivate_all_homes(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    c.slow_call(&bus, "DeactivateAllHomes", |_| Ok(()))?
        .map(|_| 0)
        .map_err(|e| failed(&e, "Failed to deactivate all homes"))
}

pub fn verb_with_home(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    let name = args[1].as_str();
    let cmdline = if args.len() < 3 {
        vec![get_shell().map_err(|e| log_error_errno!(e, "Failed to acquire shell"))?]
    } else {
        args[2..].to_vec()
    };

    let mut secret = acquire_passed_secrets(name)?;
    let please_suspend = getenv_bool("SYSTEMD_PLEASE_SUSPEND_HOME").unwrap_or(false);
    let reply = call_with_secret(c, &bus, "AcquireHome", name, &mut secret, |m, secret| {
        m.append(name)?;
        bus_message_append_secret(m, secret)?;
        m.append(&please_suspend)
    })?;
    // As long as this is open, the home stays active.
    let acquired_fd: OwnedFd = reply
        .read::<BorrowedFd>()
        .map_err(bus_log_parse_error)?
        .as_fd()
        .try_clone_to_owned()
        .map_err(|e| log_error_errno!(e, "Failed to duplicate acquired fd"))?;
    drop(reply);

    let reply = bus_call_method(&bus, &c.bus_mgr(), "GetHomeByName", &(name,))
        .map_err(|e| failed(&e, "Failed to inspect home"))?;
    let (_, _, _, _, home, _, _) = reply
        .read_args::<(u32, &str, u32, &str, &str, &str, ObjectPath)>()
        .map_err(bus_log_parse_error)?;

    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::LOG
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::REOPEN_LOG;
    let pidref = match pidref_safe_fork("(with)", flags)? {
        ForkResult::Parent(pidref) => pidref,
        ForkResult::Child(_) => {
            if let Err(e) = nix::unistd::chdir(home) {
                log_error_errno!(e, "Failed to change to directory {home}");
            } else {
                let e = execvp_safe(&cmdline[0], &cmdline);
                log_error_errno!(e, "Failed to execute {}", cmdline[0]);
            }
            // SAFETY: ends the child without running what the parent wants to run at its end.
            unsafe { libc::_exit(255) }
        }
    };
    let ret =
        pidref_wait_for_terminate_and_check(Some(&cmdline[0]), &pidref, WaitFlags::LOG_ABNORMAL);
    drop(acquired_fd);

    if let Err(e) = c.slow_call(&bus, "ReleaseHome", |m| m.append(name))? {
        if !e.has_name(BUS_ERROR_HOME_BUSY) {
            return Err(failed(&e, "Failed to release user home"));
        }
        log_notice!("Not deactivating home directory of {name}, as it is still used.");
    }
    ret
}

pub fn verb_authenticate_homes(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    c.open_agent();
    if args.len() < 2 {
        return call_with_name_and_secret(c, &bus, "AuthenticateHome", &getusername_malloc());
    }
    let mut r = Ok(0);
    for name in &args[1..] {
        gather(
            &mut r,
            call_with_name_and_secret(c, &bus, "AuthenticateHome", name),
        );
    }
    r
}

pub fn verb_adopt_home(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    c.open_agent();
    let mut ret = Ok(0);
    for path in &args[1..] {
        if let Err(e) = c.slow_call(&bus, "AdoptHome", |m| m.append_args(&(path.as_str(), 0u64)))? {
            gather(&mut ret, Err(failed(&e, "Failed to adopt home")));
        }
    }
    ret
}

pub fn register_home_common(c: &Context, bus: Option<&Bus>, v: &Value) -> Result<i32> {
    let own;
    let bus = match bus {
        Some(bus) => bus,
        None => {
            own = c.acquire_bus()?;
            &own
        }
    };
    let formatted = json::format(v, FormatFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to format JSON record"))?;
    c.slow_call(bus, "RegisterHome", |m| m.append(formatted.as_str()))?
        .map(|_| 0)
        .map_err(|e| failed(&e, "Failed to register home"))
}

/// `name` is what messages call the file.
fn register_home_one(c: &Context, bus: &Bus, path: &str, name: &str) -> Result<i32> {
    let v = parse_object_file(path).map_err(|e| {
        log_error_errno!(
            e.errno,
            "[{name}:{}:{}] Failed to parse user record",
            e.line,
            e.column
        )
    })?;
    register_home_common(c, Some(bus), &v)
}

pub fn verb_register_home(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    c.open_agent();

    if let Some(identity) = &c.identity {
        if args.len() > 1 {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Not accepting an arguments if --identity= is specified, refusing."
            ));
        }
        return register_home_one(c, &bus, identity, identity);
    }
    if args.len() == 1 || (args.len() == 2 && args[1] == "-") {
        return register_home_one(c, &bus, "-", "<stdio>");
    }

    let mut r = Ok(0);
    for path in &args[1..] {
        if path == "-" {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Refusing reading from standard input if multiple user records are specified."
            ));
        }
        gather(&mut r, register_home_one(c, &bus, path, path));
    }
    r
}

pub fn verb_unregister_home(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    c.open_agent();
    call_for_each(
        c,
        &bus,
        "UnregisterHome",
        &args[1..],
        "Failed to unregister home",
    )
}

pub fn verb_lock_home(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    call_for_each(c, &bus, "LockHome", &args[1..], "Failed to lock home")
}

pub fn verb_unlock_home(args: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    let mut ret = Ok(0);
    for name in &args[1..] {
        gather(
            &mut ret,
            call_with_name_and_secret(c, &bus, "UnlockHome", name),
        );
    }
    ret
}

pub fn verb_lock_all_homes(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    c.slow_call(&bus, "LockAllHomes", |_| Ok(()))?
        .map(|_| 0)
        .map_err(|e| failed(&e, "Failed to lock all homes"))
}

pub fn verb_rebalance(_: &[String], _: usize, c: &mut Context) -> Result<i32> {
    let bus = c.acquire_bus()?;
    match c.slow_call(&bus, "Rebalance", |_| Ok(()))? {
        Ok(_) => log_info!("Completed rebalancing."),
        Err(e) if e.has_name(BUS_ERROR_REBALANCE_NOT_NEEDED) => {
            log_info!("No homes needed rebalancing.");
        }
        Err(e) => return Err(failed(&e, "Failed to rebalance")),
    }
    Ok(0)
}
