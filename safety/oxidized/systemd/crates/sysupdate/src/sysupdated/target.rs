//! What can be updated on its own, as objects on the bus.

use std::cell::Cell;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::rc::Rc;

use nix::fcntl::OFlag;

use sd_basic::bus_label::{bus_label_escape, bus_label_unescape};
use sd_basic::dropin::{drop_in_file, write_drop_in};
use sd_basic::errno::{errno_of, strerror};
use sd_basic::escape::{ShellEscapeFlags, quote_command_line};
use sd_basic::log::{LOG_DEBUG, LOG_ERR, log_enabled};
use sd_basic::pidref::KillOnDrop;
use sd_basic::process_util::{ForkResult, pidref_safe_fork_full};
use sd_basic::string_util::{VersionFlags, one_zero, true_false, version_is_valid, yes_no};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full};
use sd_bus::bus_objects::{
    ObjectContext, SD_BUS_VTABLE_PROPERTY_CONST, SD_BUS_VTABLE_UNPRIVILEGED,
};
use sd_bus::names::{
    BUS_ERROR_NO_UPDATE_CANDIDATE, SD_BUS_ERROR_INVALID_ARGS, SD_BUS_ERROR_NOT_SUPPORTED,
};
use sd_bus::{BusResult, Error, Message, Vtable};
use sd_daemon_shared::bus_object::BusObjectImplementation;
use sd_daemon_shared::bus_polkit::bus_verify_polkit_async;
use sd_machine_shared::discover_image::ImageType;
use sd_varlink::json::{self, FormatFlags, Kind, ParseFlags, Value, variant_strv};

use crate::sysupdate_target::TargetClass;
use crate::sysupdate_util::{SD_SYSUPDATE_FLAGS_ALL, SD_SYSUPDATE_OFFLINE, feature_name_valid};

use super::job::{FORK_FLAGS, JobParameters, JobType, exec_sysupdate, job_start};
use super::manager::manager_ensure_targets;
use super::{Manager, Object};

const FEATURES_DROPIN_NAME: &str = "systemd-sysupdate-enabled";
const DROPIN_DIR: &str = "/etc/sysupdate.d";

pub struct Target {
    pub class: TargetClass,
    pub name: String,
    pub path: String,
    /// What appears in the object path.
    pub id: String,
    /// `None` for the host and components.
    pub image_type: Option<ImageType>,
    /// A job has the target for itself.
    pub busy: Cell<bool>,
}

pub fn target_new(
    class: TargetClass,
    name: &str,
    path: &str,
    image_type: Option<ImageType>,
) -> Target {
    Target {
        class,
        name: name.to_string(),
        path: path.to_string(),
        id: match class {
            TargetClass::Host => "host".to_string(),
            _ => format!("{class}:{name}"),
        },
        image_type,
        busy: Cell::new(false),
    }
}

/// The switch of systemd-sysupdate for the target, `None` for the host.
pub fn target_get_argument(t: &Target) -> Option<String> {
    match (t.class, t.image_type) {
        (TargetClass::Host, _) => None,
        (TargetClass::Component, _) => Some(format!("--component={}", t.name)),
        (_, Some(ImageType::Directory | ImageType::Subvolume)) => {
            Some(format!("--root={}", t.path))
        }
        _ => Some(format!("--image={}", t.path)),
    }
}

/// Runs systemd-sysupdate and waits for what it prints.
fn sysupdate_run_simple(t: Option<&Target>, arguments: &[&str]) -> Result<Value> {
    let (read, write) = nix::unistd::pipe2(OFlag::O_CLOEXEC)?;
    let stdio = [-1, write.as_raw_fd(), libc::STDERR_FILENO];
    let child = match pidref_safe_fork_full("(sd-sysupdate)", Some(stdio), &mut [], FORK_FLAGS)? {
        ForkResult::Parent(pidref) => KillOnDrop {
            pidref,
            signal: libc::SIGKILL,
        },
        ForkResult::Child(_) => {
            let mut cmd = vec!["systemd-sysupdate".to_string(), "--json=short".to_string()];
            cmd.extend(t.and_then(target_get_argument));
            cmd.extend(arguments.iter().map(ToString::to_string));
            if log_enabled(LOG_DEBUG) {
                log_debug!(
                    "Spawning sysupdate: {}",
                    quote_command_line(&cmd, ShellEscapeFlags::EMPTY)
                );
            }
            exec_sysupdate(&cmd)
        }
    };
    drop(write);
    let r = json::parse_file(&mut File::from(read), Some("stdout"), ParseFlags::empty());
    drop(child);
    r.map_err(|e| log_debug_errno!(e.errno, "Failed to parse JSON"))
}

fn bad_json(level: i32, verb: &str, message: &str) -> Errno {
    log_full!(
        level,
        "Invalid JSON response from 'systemd-sysupdate {verb}': {message}"
    );
    Errno::EPROTO
}

fn invalid_args(message: &str) -> Error {
    Error::new(SD_BUS_ERROR_INVALID_ARGS, message)
}

fn target_of(o: &Object) -> Result<&Rc<Target>> {
    match o {
        Object::Target(t) => Ok(t),
        // Never happens, since the table is only used for targets.
        Object::Manager | Object::Job(_) => Err(Errno::ENXIO),
    }
}

/// Upstream asserts that there is output. We reply with an error if not.
fn output(v: Option<&Value>) -> Result<&Value> {
    v.ok_or(Errno::EPROTO)
}

/// False if polkit is still to answer. Then the message is dispatched once more.
fn verify_polkit(
    m: &mut Manager,
    t: &Target,
    msg: &Message,
    action: &str,
    more_details: &[(&str, &str)],
) -> BusResult<bool> {
    let mut details = vec![("class", t.class.as_str()), ("name", t.name.as_str())];
    details.extend(more_details);
    bus_verify_polkit_async(m, msg, action, &details)
}

fn start(m: &mut Manager, t: &Rc<Target>, msg: &Message, p: JobParameters) -> BusResult {
    job_start(m, t, msg, p)
        .map_err(|e| Error::from_errno(e, format!("Failed to start job: {}", strerror(e))))
}

const POLKIT_CHECK: &str = "org.freedesktop.sysupdate1.check";

fn verify_flags(flags: u64) -> BusResult {
    if flags & !SD_SYSUPDATE_FLAGS_ALL != 0 {
        return Err(invalid_args("Invalid flags specified"));
    }
    Ok(())
}

fn verify_flags_zero(flags: u64) -> BusResult {
    if flags != 0 {
        return Err(invalid_args("Flags must be 0"));
    }
    Ok(())
}

fn verify_version(version: &str) -> BusResult {
    if !version_is_valid(
        version,
        VersionFlags::ALLOW_UNDERSCORE | VersionFlags::ALLOW_PLUS,
    ) {
        return Err(invalid_args("Invalid version"));
    }
    Ok(())
}

fn target_method_list_finish(msg: &Message, v: Option<&Value>) -> BusResult {
    let all = output(v)?
        .get("all")
        .ok_or_else(|| bad_json(LOG_ERR, "list", "Missing key 'all'"))?;
    let versions =
        variant_strv(all).map_err(|_e| bad_json(LOG_ERR, "list", "Key 'all' should be strv"))?;
    Ok(msg.reply_method_return(&(versions,))?)
}

fn target_method_list(m: &mut Manager, o: &Object, msg: &Message) -> BusResult {
    let t = target_of(o)?;
    let flags: u64 = msg.read()?;
    verify_flags(flags)?;
    let offline = flags & SD_SYSUPDATE_OFFLINE != 0;
    let details = [("offline", one_zero(offline))];
    if !verify_polkit(m, t, msg, POLKIT_CHECK, &details)? {
        return Ok(());
    }
    start(
        m,
        t,
        msg,
        JobParameters {
            job_type: JobType::List,
            offline,
            version: None,
            feature: None,
            complete: target_method_list_finish,
            detach: false,
        },
    )
}

/// Also for DescribeFeature().
fn target_method_describe_finish(msg: &Message, v: Option<&Value>) -> BusResult {
    let text = json::format(output(v)?, FormatFlags::empty())?;
    Ok(msg.reply_method_return(&(text,))?)
}

fn target_method_describe(m: &mut Manager, o: &Object, msg: &Message) -> BusResult {
    let t = target_of(o)?;
    let (version, flags): (&str, u64) = msg.read_args()?;
    verify_version(version)?;
    verify_flags(flags)?;
    let offline = flags & SD_SYSUPDATE_OFFLINE != 0;
    let details = [("version", version), ("offline", one_zero(offline))];
    if !verify_polkit(m, t, msg, POLKIT_CHECK, &details)? {
        return Ok(());
    }
    start(
        m,
        t,
        msg,
        JobParameters {
            job_type: JobType::Describe,
            offline,
            version: Some(version.to_string()),
            feature: None,
            complete: target_method_describe_finish,
            detach: false,
        },
    )
}

fn target_method_check_new_finish(msg: &Message, v: Option<&Value>) -> BusResult {
    let available = output(v)?
        .get("available")
        .ok_or_else(|| bad_json(LOG_ERR, "check-new", "Missing key 'available'"))?;
    let reply = if available.is_null() {
        ""
    } else {
        available.as_str().ok_or(Errno::EINVAL)?
    };
    Ok(msg.reply_method_return(&(reply,))?)
}

fn target_method_check_new(m: &mut Manager, o: &Object, msg: &Message) -> BusResult {
    let t = target_of(o)?;
    if !verify_polkit(m, t, msg, POLKIT_CHECK, &[("offline", "0")])? {
        return Ok(());
    }
    start(
        m,
        t,
        msg,
        JobParameters {
            job_type: JobType::CheckNew,
            offline: false,
            version: None,
            feature: None,
            complete: target_method_check_new_finish,
            detach: false,
        },
    )
}

// These are for jobs that succeed before there was anything to do: either there is no candidate, or the version that was
// asked for is there already.

fn target_method_acquire_finished_early(_: &Message, _: Option<&Value>) -> BusResult {
    Err(Error::new(
        BUS_ERROR_NO_UPDATE_CANDIDATE,
        "Job exited successfully with no work to do, assume already acquired",
    ))
}

fn target_method_install_finished_early(_: &Message, _: Option<&Value>) -> BusResult {
    Err(Error::new(
        BUS_ERROR_NO_UPDATE_CANDIDATE,
        "Job exited successfully with no work to do, assume already installed",
    ))
}

/// Acquire() and Install() are two parts of an update, for which there is only one polkit action.
fn update(m: &mut Manager, o: &Object, msg: &Message, job_type: JobType) -> BusResult {
    let t = target_of(o)?;
    let (version, flags): (&str, u64) = msg.read_args()?;
    verify_flags_zero(flags)?;
    let action = if version.is_empty() {
        "org.freedesktop.sysupdate1.update"
    } else {
        verify_version(version)?;
        "org.freedesktop.sysupdate1.update-to-version"
    };
    if !verify_polkit(m, t, msg, action, &[("version", version)])? {
        return Ok(());
    }
    start(
        m,
        t,
        msg,
        JobParameters {
            job_type,
            offline: false,
            version: Some(version.to_string()),
            feature: None,
            complete: if job_type == JobType::Acquire {
                target_method_acquire_finished_early
            } else {
                target_method_install_finished_early
            },
            detach: true,
        },
    )
}

fn target_method_acquire(m: &mut Manager, o: &Object, msg: &Message) -> BusResult {
    update(m, o, msg, JobType::Acquire)
}

fn target_method_install(m: &mut Manager, o: &Object, msg: &Message) -> BusResult {
    update(m, o, msg, JobType::Install)
}

fn target_method_vacuum_finish(msg: &Message, v: Option<&Value>) -> BusResult {
    let v = output(v)?;
    let count = |key: &str| -> Result<u32> {
        let v = v
            .get(key)
            .ok_or_else(|| bad_json(LOG_ERR, "vacuum", &format!("Missing key '{key}'")))?;
        json::unsigned(v)
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| {
                bad_json(
                    LOG_ERR,
                    "vacuum",
                    &format!("Key '{key}' should be an unsigned int"),
                )
            })
    };
    let reply = (count("removed")?, count("disabledTransfers")?);
    Ok(msg.reply_method_return(&reply)?)
}

fn target_method_vacuum(m: &mut Manager, o: &Object, msg: &Message) -> BusResult {
    let t = target_of(o)?;
    if !verify_polkit(m, t, msg, "org.freedesktop.sysupdate1.vacuum", &[])? {
        return Ok(());
    }
    start(
        m,
        t,
        msg,
        JobParameters {
            job_type: JobType::Vacuum,
            offline: false,
            version: None,
            feature: None,
            complete: target_method_vacuum_finish,
            detach: false,
        },
    )
}

fn run_list(t: &Target) -> Result<Value> {
    sysupdate_run_simple(Some(t), &["--offline", "list"])
        .map_err(|e| log_error_errno!(e, "Failed to run 'systemd-sysupdate list'"))
}

fn target_method_get_version(_: &mut Manager, o: &Object, msg: &Message) -> BusResult {
    let v = run_list(target_of(o)?)?;
    let version = v
        .get("current")
        .or_else(|| v.get("current+pending"))
        .ok_or_else(|| {
            bad_json(
                LOG_ERR,
                "list",
                "Missing key 'current' or 'current+pending'",
            )
        })?;
    let version = match version.kind() {
        Kind::Null => "",
        Kind::String(s) => s,
        _ => {
            return Err(bad_json(LOG_ERR, "list", "Key 'current' should be a string").into());
        }
    };
    Ok(msg.reply_method_return(&(version,))?)
}

pub fn target_get_appstream(t: &Target) -> Result<Vec<String>> {
    let v = run_list(t)?;
    let urls = v
        .get("appstreamUrls")
        .ok_or_else(|| bad_json(LOG_ERR, "list", "Missing key 'appstreamUrls'"))?;
    variant_strv(urls).map_err(|_e| bad_json(LOG_ERR, "list", "Key 'appstreamUrls' should be strv"))
}

fn target_method_get_appstream(_: &mut Manager, o: &Object, msg: &Message) -> BusResult {
    let urls = target_get_appstream(target_of(o)?)?;
    Ok(msg.reply_method_return(&(urls,))?)
}

fn target_method_list_features(_: &mut Manager, o: &Object, msg: &Message) -> BusResult {
    let t = target_of(o)?;
    verify_flags_zero(msg.read()?)?;
    let v = sysupdate_run_simple(Some(t), &["--offline", "features"])?;
    let features = variant_strv(v.get("features").ok_or(Errno::EINVAL)?)?;
    Ok(msg.reply_method_return(&(features,))?)
}

fn target_method_describe_feature(m: &mut Manager, o: &Object, msg: &Message) -> BusResult {
    let t = target_of(o)?;
    let (feature, flags): (&str, u64) = msg.read_args()?;
    if !feature_name_valid(feature) {
        return Err(invalid_args("Invalid feature name"));
    }
    verify_flags_zero(flags)?;
    start(
        m,
        t,
        msg,
        JobParameters {
            job_type: JobType::DescribeFeature,
            offline: false,
            version: None,
            feature: Some(feature.to_string()),
            complete: target_method_describe_finish,
            detach: false,
        },
    )
}

fn target_method_set_feature_enabled(m: &mut Manager, o: &Object, msg: &Message) -> BusResult {
    let t = target_of(o)?;
    if t.class != TargetClass::Host {
        return Err(Error::new(
            SD_BUS_ERROR_NOT_SUPPORTED,
            "For now, features can only be managed on the host system.",
        ));
    }
    let (feature, enabled, flags): (&str, i32, u64) = msg.read_args()?;
    if !feature_name_valid(feature) {
        return Err(invalid_args("The specified feature is invalid"));
    }
    verify_flags_zero(flags)?;
    let feature = if feature.ends_with(".feature") {
        feature.to_string()
    } else {
        format!("{feature}.feature")
    };

    let details = [
        ("feature", feature.as_str()),
        (
            "enabled",
            if enabled >= 0 {
                true_false(enabled != 0)
            } else {
                "unset"
            },
        ),
    ];
    if !verify_polkit(
        m,
        t,
        msg,
        "org.freedesktop.sysupdate1.manage-features",
        &details,
    )? {
        return Ok(());
    }

    // Nobody will name a drop-in 50-systemd-sysupdate-enabled.conf, we assume.
    if enabled < 0 {
        let (_, path) = drop_in_file(DROPIN_DIR, &feature, Some(50), FEATURES_DROPIN_NAME)?;
        std::fs::remove_file(path).map_err(|e| errno_of(&e))?;
    } else {
        let data = format!(
            "# Generated via org.freedesktop.sysupdate1 D-Bus interface\n\n[Feature]\nEnabled={}\n",
            yes_no(enabled != 0)
        );
        write_drop_in(DROPIN_DIR, &feature, Some(50), FEATURES_DROPIN_NAME, &data)?;
    }
    Ok(msg.reply_method_return(&())?)
}

/// The components of a target, or of the host, and whether there is an installation that is not a component.
pub fn target_list_components(t: Option<&Target>) -> Result<(Vec<String>, bool)> {
    let bad = |message: &str| bad_json(LOG_DEBUG, "components", message);
    let v = sysupdate_run_simple(t, &["components"])
        .map_err(|e| log_debug_errno!(e, "Failed to run 'systemd-sysupdate components'"))?;
    let have_default = v
        .get("default")
        .ok_or_else(|| bad("Missing key 'default'"))?
        .as_bool()
        .unwrap_or(false);
    let components = v
        .get("components")
        .ok_or_else(|| bad("Missing key 'components'"))?;
    let components =
        variant_strv(components).map_err(|_e| bad("Key 'components' should be a strv"))?;
    Ok((components, have_default))
}

const PATH: &str = "/org/freedesktop/sysupdate1/target";

fn target_object_find(m: &mut Manager, c: &ObjectContext<'_>) -> BusResult<Option<Object>> {
    let Some(p) = c.path.strip_prefix(PATH).and_then(|p| p.strip_prefix('/')) else {
        return Ok(None);
    };
    manager_ensure_targets(m);
    Ok(m.targets
        .get(&bus_label_unescape(p))
        .cloned()
        .map(Object::Target))
}

pub fn target_bus_path(t: &Target) -> String {
    format!("{PATH}/{}", bus_label_escape(&t.id))
}

fn target_node_enumerator(m: &mut Manager, _: &ObjectContext<'_>) -> BusResult<Vec<String>> {
    manager_ensure_targets(m);
    Ok(m.targets.values().map(|t| target_bus_path(t)).collect())
}

macro_rules! property {
    ($name:literal, |$t:ident| $value:expr) => {
        Vtable::property(
            $name,
            "s",
            |_, o, reply| {
                let $t = target_of(o)?;
                Ok(reply.append(&$value)?)
            },
            SD_BUS_VTABLE_PROPERTY_CONST,
        )
    };
}

macro_rules! method {
    ($name:literal, $args:expr, $result:expr, $handler:expr) => {
        Vtable::method($name, $args, $result, $handler, SD_BUS_VTABLE_UNPRIVILEGED)
    };
}

static TARGET_VTABLE: Vtable<Manager, Object> = Vtable::new(
    0,
    &[
        property!("Class", |t| t.class.as_str()),
        property!("Name", |t| t.name.as_str()),
        property!("Path", |t| t.path.as_str()),
        method!(
            "List",
            &[("t", "flags")],
            &[("as", "versions")],
            target_method_list
        ),
        method!(
            "Describe",
            &[("s", "version"), ("t", "flags")],
            &[("s", "json")],
            target_method_describe
        ),
        method!(
            "CheckNew",
            &[],
            &[("s", "new_version")],
            target_method_check_new
        ),
        method!(
            "Acquire",
            &[("s", "new_version"), ("t", "flags")],
            &[("s", "new_version"), ("t", "job_id"), ("o", "job_path")],
            target_method_acquire
        ),
        method!(
            "Install",
            &[("s", "new_version"), ("t", "flags")],
            &[("s", "new_version"), ("t", "job_id"), ("o", "job_path")],
            target_method_install
        ),
        method!(
            "Vacuum",
            &[],
            &[("u", "instances"), ("u", "disabled_transfers")],
            target_method_vacuum
        ),
        method!(
            "GetAppStream",
            &[],
            &[("as", "appstream")],
            target_method_get_appstream
        ),
        method!(
            "GetVersion",
            &[],
            &[("s", "version")],
            target_method_get_version
        ),
        method!(
            "ListFeatures",
            &[("t", "flags")],
            &[("as", "features")],
            target_method_list_features
        ),
        method!(
            "DescribeFeature",
            &[("s", "feature"), ("t", "flags")],
            &[("s", "json")],
            target_method_describe_feature
        ),
        method!(
            "SetFeatureEnabled",
            &[("s", "feature"), ("i", "enabled"), ("t", "flags")],
            &[],
            target_method_set_feature_enabled
        ),
    ],
);

pub const TARGET_OBJECT: BusObjectImplementation<Manager, Object> = BusObjectImplementation {
    fallback_vtables: &[(&TARGET_VTABLE, target_object_find)],
    node_enumerator: Some(target_node_enumerator),
    ..BusObjectImplementation::new(PATH, "org.freedesktop.sysupdate1.Target")
};
