//! Making the new record of a user from an old one, a file and the options.

use std::fs::File;
use std::os::fd::{AsFd, BorrowedFd};

use indexmap::IndexMap;
use nix::dir::Dir;
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use sd_basic::ask_password_api::Passwords;
use sd_basic::dirent_util::read_entries_no_type;
use sd_basic::fs_util::xopenat;
use sd_basic::id128::sd_id128_get_machine;
use sd_basic::log::{LOG_DEBUG, log_enabled};
use sd_basic::path_util::path_join;
use sd_basic::stat_util::fd_verify_regular;
use sd_basic::time::now;
use sd_basic::{
    Errno, Result, log_error_errno, log_warning, log_warning_errno, log_warning_errno_field,
};
use sd_bus::{Bus, Message, ObjectPath};
use sd_bus_shared::bus_locator::bus_call_method;
use sd_bus_shared::bus_util::bus_log_parse_error;
use sd_home_shared::{SecretRecord, erase_json, home_system_blob_dir};
use sd_shared::log_error_synthetic;
use sd_userdb::user_record::suitable_blob_filename;
use sd_userdb::{UserRecord, UserRecordLoadFlags as L};
use sd_varlink::json::{self, FormatFlags, ParseError, ParseFlags, Value};

use crate::homectl_fido2::identity_add_fido2_parameters;
use crate::homectl_pkcs11::identity_add_pkcs11_key_data;
use crate::homectl_recovery_key::identity_add_recovery_key;
use crate::{Context, failed, is_blank_object};

/// `sd_json_parse_file()` of an object, "-" being standard input.
pub fn parse_object_file(path: &str) -> std::result::Result<Value, ParseError> {
    if path == "-" {
        return json::parse_file(
            &mut std::io::stdin(),
            Some("<stdin>"),
            ParseFlags::MUST_BE_OBJECT,
        );
    }
    let mut f = File::open(path).map_err(|e| ParseError {
        errno: sd_basic::errno::errno_of(&e),
        line: 0,
        column: 0,
    })?;
    json::parse_file(&mut f, Some(path), ParseFlags::MUST_BE_OBJECT)
}

fn parse_identity(path: &str) -> Result<Value> {
    parse_object_file(path).map_err(|e| {
        log_error_errno!(
            e.errno,
            "Failed to parse identity at {}:{}",
            e.line,
            e.column
        )
    })
}

fn update_last_change(v: &mut Value, with_password: bool, override_: bool) -> Result {
    let n = now(libc::CLOCK_REALTIME);
    let mut update = |field: &str| {
        if let Some(c) = v.get(field) {
            if !override_ {
                return Ok(());
            }
            let u = json::unsigned(c).ok_or_else(|| {
                log_error_synthetic!(
                    Errno::EINVAL,
                    "{field} field is not an unsigned integer, refusing."
                )
            })?;
            if u >= n {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "{field} is from the future, can't update."
                ));
            }
        }
        json::set_field(v, field, n.into())
            .map_err(|e| log_error_errno!(e, "Failed to update {field}"))
    };
    update("lastChangeUSec")?;
    if with_password {
        update("lastPasswordChangeUSec")?;
    }
    Ok(())
}

fn filter(v: &mut Value, fields: &[String], what: &str) -> Result {
    let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
    json::filter(v, &fields)
        .map(drop)
        .map_err(|e| log_error_errno!(e, "{what}"))
}

/// Leaves out the object if there is nothing in it.
fn set_or_drop_object(v: &mut Value, field: &str, value: Value) -> Result {
    let (dropped, updated) = match field {
        "privileged" => ("privileged part", "privileged part"),
        _ => ("resource limits field", "resource limits"),
    };
    if is_blank_object(&value) {
        json::filter(v, &[field])
            .map(drop)
            .map_err(|e| log_error_errno!(e, "Failed to drop {dropped} from identity"))
    } else {
        json::set_field(v, field, value)
            .map_err(|e| log_error_errno!(e, "Failed to update {updated} of identity"))
    }
}

/// The new `perMachine` array: one entry for this machine and one for all others, after what is there
/// for whatever else.
fn apply_per_machine_changes(c: &Context, per_machine: Option<&Value>) -> Result<Value> {
    let mid =
        sd_id128_get_machine().map_err(|e| log_error_errno!(e, "Failed to acquire machine ID"))?;
    let mmid = Value::from(mid.to_string());

    let set_match = |v: &mut Value, field: &str| {
        json::set_field(v, field, mmid.clone())
            .map_err(|e| log_error_errno!(e, "Failed to set {field} field"))
    };

    let Some(per_machine) = per_machine else {
        let mut positive = c.identity_extra_this_machine.clone();
        let mut negative = c.identity_extra_other_machines.clone();
        if !c.identity_extra_rlimits.is_null() {
            json::set_field(
                &mut positive,
                "resourceLimits",
                c.identity_extra_rlimits.clone(),
            )
            .map_err(|e| log_error_errno!(e, "Failed to update resource limits of identity"))?;
        }

        let mut array = Value::NULL;
        for (v, field) in [
            (&mut positive, "matchMachineId"),
            (&mut negative, "matchNotMachineId"),
        ] {
            if !v.is_null() {
                set_match(v, field)?;
                json::append_array(&mut array, v.clone())
                    .map_err(|e| log_error_errno!(e, "Failed to append to perMachine array"))?;
            }
        }
        return Ok(array);
    };

    let per_machine = per_machine.as_array().ok_or_else(|| {
        log_error_synthetic!(Errno::EINVAL, "perMachine field is not an array, refusing.")
    })?;
    let mut array = Vec::new();
    let mut positive = Value::NULL;
    let mut negative = Value::NULL;
    for z in per_machine {
        if !z.is_object() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "perMachine entry is not an object, refusing."
            ));
        }
        let is_mmid = |field| z.get(field).is_some_and(|u| json::equal(u, &mmid));
        let merged = if is_mmid("matchMachineId") {
            &mut positive
        } else if is_mmid("matchNotMachineId") {
            &mut negative
        } else {
            array.push(z.clone());
            continue;
        };
        json::merge_object(merged, z)
            .map_err(|e| log_error_errno!(e, "Failed to merge perMachine entry"))?;
    }

    filter(
        &mut positive,
        &c.identity_filter,
        "Failed to filter perMachine",
    )?;
    filter(
        &mut negative,
        &c.identity_filter,
        "Failed to filter perMachine",
    )?;
    for (v, extra) in [
        (&mut positive, &c.identity_extra_this_machine),
        (&mut negative, &c.identity_extra_other_machines),
    ] {
        json::merge_object(v, extra)
            .map_err(|e| log_error_errno!(e, "Failed to merge in perMachine fields"))?;
    }

    if !c.identity_filter_rlimits.is_empty() || !c.identity_extra_rlimits.is_null() {
        let mut rlv = positive
            .get("resourceLimits")
            .cloned()
            .unwrap_or(Value::NULL);
        filter(
            &mut rlv,
            &c.identity_filter_rlimits,
            "Failed to filter resource limits",
        )?;
        json::merge_object(&mut rlv, &c.identity_extra_rlimits)
            .map_err(|e| log_error_errno!(e, "Failed to set resource limits"))?;
        set_or_drop_object(&mut positive, "resourceLimits", rlv)?;
    }

    for (mut v, field) in [
        (positive, "matchMachineId"),
        (negative, "matchNotMachineId"),
    ] {
        if !is_blank_object(&v) {
            set_match(&mut v, field)?;
            array.push(v);
        }
    }
    Ok(Value::from(array))
}

fn apply_identity_changes(c: &Context, v: &mut Value) -> Result {
    filter(v, &c.identity_filter, "Failed to filter identity")?;
    json::merge_object(v, &c.identity_extra)
        .map_err(|e| log_error_errno!(e, "Failed to merge identities"))?;

    if !c.identity_extra_this_machine.is_null()
        || !c.identity_extra_other_machines.is_null()
        || !c.identity_filter.is_empty()
    {
        let per_machine = apply_per_machine_changes(c, v.get("perMachine"))?;
        json::set_field(v, "perMachine", per_machine)
            .map_err(|e| log_error_errno!(e, "Failed to update per machine record"))?;
    }

    if !c.identity_extra_privileged.is_null() || !c.identity_filter.is_empty() {
        let mut privileged = v.get("privileged").cloned().unwrap_or(Value::NULL);
        filter(
            &mut privileged,
            &c.identity_filter,
            "Failed to filter identity (privileged part)",
        )?;
        json::merge_object(&mut privileged, &c.identity_extra_privileged)
            .map_err(|e| log_error_errno!(e, "Failed to merge identities (privileged part)"))?;
        set_or_drop_object(v, "privileged", privileged)?;
    }

    if !c.identity_filter_rlimits.is_empty() {
        // Resource limits are only filtered here, new ones go into the perMachine section.
        let mut rlv = v.get("resourceLimits").cloned().unwrap_or(Value::NULL);
        filter(
            &mut rlv,
            &c.identity_filter_rlimits,
            "Failed to filter resource limits",
        )?;
        set_or_drop_object(v, "resourceLimits", rlv)?;
    }
    Ok(())
}

/// Users are regular ones unless the record says otherwise.
fn add_disposition(v: &mut Value) -> Result {
    if v.get("disposition").is_some() {
        return Ok(());
    }
    json::set_field(v, "disposition", "regular".into())
        .map_err(|e| log_error_errno!(e, "Failed to set disposition field"))
}

/// Adds the keys that were asked for, and returns the recovery key if that is one of them.
fn add_keys(c: &Context, v: &mut Value) -> Result<Option<Passwords>> {
    for i in &c.pkcs11_token_uri {
        identity_add_pkcs11_key_data(v, i)?;
    }
    for i in &c.fido2_device {
        identity_add_fido2_parameters(v, i, c.fido2_lock_with, c.fido2_cred_alg)?;
    }
    let recovery_key = c
        .recovery_key
        .then(|| identity_add_recovery_key(v))
        .transpose()?;
    Ok(recovery_key.map(|key| Passwords::from(vec![key])))
}

/// Loads the record, and overwrites the secrets that are left in `v`.
fn load(mut v: Value, flags: L) -> Result<SecretRecord> {
    let hr = UserRecord::load(&v, flags | L::LOG | L::PERMISSIVE).map(SecretRecord::from);
    if let Some(secret) = v.get_mut("secret") {
        erase_json(secret);
    }
    hr
}

fn dump_debug(v: &Value) {
    if log_enabled(LOG_DEBUG) {
        let _ = json::dump(Some(v), FormatFlags::PRETTY, &mut sd_basic::stdio::stdout());
    }
}

pub fn acquire_new_home_record(
    c: &Context,
    input: Option<&Value>,
) -> Result<(SecretRecord, Option<Passwords>)> {
    let mut v = match (&c.identity, input) {
        (Some(_), Some(_)) => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "Two identity records specified, refusing."
            ));
        }
        (Some(identity), None) => parse_identity(identity)?,
        (None, input) => input.cloned().unwrap_or(Value::NULL),
    };

    apply_identity_changes(c, &mut v)?;
    add_disposition(&mut v)?;
    let recovery_key = add_keys(c, &mut v)?;
    update_last_change(&mut v, true, false)?;
    dump_debug(&v);

    let signature = if c.seize {
        L::STRIP_SIGNATURE
    } else {
        L::ALLOW_SIGNATURE
    };
    let hr = load(
        v,
        L::REQUIRE_REGULAR
            | L::ALLOW_SECRET
            | L::ALLOW_PRIVILEGED
            | L::ALLOW_PER_MACHINE
            | L::STRIP_BINDING
            | L::STRIP_STATUS
            | signature,
    )?;
    Ok((hr, recovery_key))
}

pub fn acquire_updated_home_record(
    c: &mut Context,
    bus: &Bus,
    username: Option<&str>,
) -> Result<(SecretRecord, Option<Passwords>)> {
    let mut v;
    if let Some(identity) = &c.identity {
        v = parse_identity(identity)?;
        if let Some(un) = v.get("userName") {
            if un
                .as_str()
                .is_none_or(|un| username.is_some_and(|u| u != un))
            {
                return Err(log_error_synthetic!(
                    Errno::EINVAL,
                    "User name specified on command line and in JSON record do not match."
                ));
            }
        } else {
            let username = username
                .ok_or_else(|| log_error_synthetic!(Errno::EINVAL, "No username specified."))?;
            json::set_field(&mut c.identity_extra, "userName", username.into())
                .map_err(|e| log_error_errno!(e, "Failed to set userName field"))?;
        }
    } else {
        if !c.identity_properties_specified() {
            return Err(log_error_synthetic!(
                Errno::EALREADY,
                "No field to change specified."
            ));
        }
        let reply = bus_call_method(
            bus,
            &c.bus_mgr(),
            "GetUserRecordByName",
            &(username.unwrap_or(""),),
        )
        .map_err(|e| failed(&e, "Failed to acquire user home record"))?;
        let (text, incomplete, _) = reply
            .read_args::<(&str, bool, ObjectPath)>()
            .map_err(bus_log_parse_error)?;
        if incomplete {
            return Err(log_error_synthetic!(
                Errno::EACCES,
                "Lacking rights to acquire user record including privileged metadata, can't update record."
            ));
        }
        v = json::parse(text, ParseFlags::MUST_BE_OBJECT)
            .map_err(|e| log_error_errno!(e.errno, "Failed to parse JSON identity"))?;
        json::filter(&mut v, &["binding", "status", "signature", "blobManifest"]).map_err(|e| {
            log_error_errno!(
                e,
                "Failed to strip binding and status from record to update"
            )
        })?;
    }

    apply_identity_changes(c, &mut v)?;
    let recovery_key = add_keys(c, &mut v)?;
    let with_password =
        !c.pkcs11_token_uri.is_empty() || !c.fido2_device.is_empty() || c.recovery_key;
    // The change of a record that the user supplied in full is as old as the record says.
    update_last_change(&mut v, with_password, c.identity.is_none())?;
    dump_debug(&v);

    let hr = load(
        v,
        L::REQUIRE_REGULAR
            | L::ALLOW_PRIVILEGED
            | L::ALLOW_PER_MACHINE
            | L::ALLOW_SECRET
            | L::ALLOW_SIGNATURE,
    )?;
    Ok((hr, recovery_key))
}

/// The files of the blob directory with what the options say about single files, `None` for one that
/// is to be deleted.
pub type Blobs = IndexMap<String, Option<std::os::fd::OwnedFd>>;

pub fn acquire_merged_blob_dir(c: &Context, hr: &UserRecord, existing: bool) -> Result<Blobs> {
    let mut blobs = Blobs::new();
    for (filename, fd) in &c.blob_files {
        let fd = fd
            .as_ref()
            .map(|fd| fd.as_fd().try_clone_to_owned())
            .transpose()
            .map_err(|e| log_error_errno!(e, "Failed to duplicate fd of {filename}"))?;
        blobs.insert(filename.clone(), fd);
    }

    let src_blob_path = if let Some(dir) = &c.blob_dir {
        dir.clone()
    } else if existing && !c.blob_clear {
        match &hr.blob_directory {
            Some(dir) => dir.clone(),
            // A record from the command line has no such field. That we know where homed has the
            // files is only right because we belong to it.
            None => path_join(&[
                &home_system_blob_dir(),
                hr.user_name.as_deref().unwrap_or(""),
            ]),
        }
    } else {
        return Ok(blobs);
    };

    let mut dir = Dir::open(
        src_blob_path.as_str(),
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| log_error_errno!(e, "Failed to open {src_blob_path}"))?;
    let entries = read_entries_no_type(&mut dir)
        .map_err(|e| log_error_errno!(e, "Failed to read {src_blob_path}"))?;
    for name in entries
        .iter()
        .map(|de| de.name.to_string_lossy().into_owned())
    {
        if blobs.contains_key(&name) {
            continue;
        }
        if !suitable_blob_filename(&name) {
            log_warning!(
                "File {name} in blob directory {src_blob_path} has an invalid filename. Skipping."
            );
            continue;
        }
        let fd = xopenat(
            dir.as_fd(),
            &name,
            OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
        )
        .map_err(|e| log_error_errno!(e, "Failed to open {name} in {src_blob_path}"))?;
        if let Err(e) = fd_verify_regular(fd.as_fd()) {
            log_warning_errno_field!(
                e,
                "Entry {name} in blob directory {src_blob_path} is not a regular file. Skipping."
            );
            continue;
        }
        blobs.insert(name, Some(fd));
    }
    Ok(blobs)
}

pub fn bus_message_append_blobs(m: &mut Message, blobs: &Blobs) -> Result {
    let fds: IndexMap<&str, BorrowedFd<'_>> = blobs
        .iter()
        .filter_map(|(name, fd)| Some((name.as_str(), fd.as_ref()?.as_fd())))
        .collect();
    m.append(&fds)
}

/// What homectl shows for a record: the text for humans or JSON.
pub fn dump_home_record(c: &Context, hr: &UserRecord) {
    if hr.incomplete {
        use std::io::Write as _;
        let _ = sd_basic::stdio::stdout().flush();
        log_warning!(
            "Warning: lacking rights to acquire privileged fields of user record of '{}', output incomplete.",
            hr.user_name.as_deref().unwrap_or("(null)")
        );
    }

    if !c.json_format_flags.enabled() {
        sd_userdb::user_record_show::user_record_show(hr, true);
        return;
    }
    let strip = match c.export_format {
        crate::ExportFormat::Full => None,
        crate::ExportFormat::Stripped => Some(L::EXTRACT_EMBEDDED),
        crate::ExportFormat::Minimal => Some(L::EXTRACT_SIGNABLE),
    };
    let stripped = strip.and_then(|flags| {
        hr.clone_with(flags | L::PERMISSIVE)
            .inspect_err(|e| {
                log_warning_errno!(*e, "Failed to strip user record, ignoring");
            })
            .ok()
    });
    let hr = stripped.as_ref().unwrap_or(hr);
    let _ = json::dump(
        Some(&hr.json),
        c.json_format_flags,
        &mut sd_basic::stdio::stdout(),
    );
}
