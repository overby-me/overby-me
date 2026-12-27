//! What generators share. `src/shared/generator.c`

use std::ffi::OsString;
use std::fs::{File, Permissions};
use std::io::{BufWriter, ErrorKind, Write};
use std::os::unix::fs::PermissionsExt;
use std::sync::OnceLock;

use sd_basic::dropin::write_drop_in;
use sd_basic::env_util::secure_getenv;
use sd_basic::escape::cescape;
use sd_basic::fstab_util::{
    fstab_filter_options, fstab_is_extrinsic, fstab_node_to_udev_node, fstab_test_option,
};
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::{
    LogTarget, log_open, log_parse_environment, log_set_prohibit_ipc, log_set_target, program_name,
};
use sd_basic::mkdir::{mkdir_parents, mkdir_parents_label};
use sd_basic::mountpoint_util::{
    fstype_has_internal_quota, fstype_is_blockdev_backed, fstype_is_ro, fstype_needs_quota,
};
use sd_basic::parse_util::safe_atou;
use sd_basic::path_util::{
    empty_or_root, fsck_exists, fsck_exists_for_fstype, is_device_path, path_equal, path_join,
    path_split_prefix_filename, path_startswith,
};
use sd_basic::special::{
    SPECIAL_FSCK_ROOT_SERVICE, SPECIAL_FSCK_USR_SERVICE, SPECIAL_GROWFS_ROOT_SERVICE,
    SPECIAL_GROWFS_SERVICE, SPECIAL_INITRD_ROOT_DEVICE_TARGET, SPECIAL_LOCAL_FS_TARGET,
    SPECIAL_NETWORK_ONLINE_TARGET, SPECIAL_NETWORK_TARGET, SPECIAL_PCRFS_ROOT_SERVICE,
    SPECIAL_PCRFS_SERVICE, SPECIAL_QUOTACHECK_ROOT_SERVICE, SPECIAL_QUOTACHECK_SERVICE,
    SPECIAL_QUOTAON_ROOT_SERVICE, SPECIAL_QUOTAON_SERVICE, SPECIAL_REMOUNT_FS_SERVICE,
    SPECIAL_VALIDATEFS_SERVICE,
};
use sd_basic::specifier::specifier_escape;
use sd_basic::string_util::empty_to_dash;
use sd_basic::time::{format_timespan, parse_sec_fix_0};
use sd_basic::tmpfile_util::fopen_temporary;
use sd_basic::unit_name::{
    unit_name_from_path, unit_name_from_path_instance, unit_name_path_escape,
    unit_name_replace_instance,
};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_warning, log_warning_errno,
};

use crate::log_error_synthetic;
use crate::main_func::invoked_by_systemd;

pub const SYSTEM_DATA_UNIT_DIR: &str = "/usr/lib/systemd/system";
const SYSTEMD_FSCK_PATH: &str = "/usr/lib/systemd/systemd-fsck";
const SYSTEMD_MAKEFS_PATH: &str = "/usr/lib/systemd/systemd-makefs";
const SYSTEMD_CRYPTSETUP_PATH: &str = "/usr/bin/systemd-cryptsetup";
const SYSTEMD_VERITYSETUP_PATH: &str = "/usr/lib/systemd/systemd-veritysetup";

fn symlink_unless_exists(to: &str, from: &str) -> Result {
    let _ = mkdir_parents(from, 0o755);
    match std::os::unix::fs::symlink(to, from) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            Err(log_error_errno!(e, "Failed to create symlink {from}"))
        }
        _ => Ok(()),
    }
}

/// Links `src` into `DST.DEP_TYPE/`, or makes it known as `dst` if there is no `dep_type`. With an `instance` it has
/// to be a template.
pub fn generator_add_symlink_full(
    dir: &str,
    dst: &str,
    dep_type: Option<&str>,
    src: &str,
    instance: Option<&str>,
) -> Result {
    let (dn, fname, is_directory) = path_split_prefix_filename(src).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to split '{src}' into directory prefix and filename"
        )
    })?;
    if is_directory {
        return Err(log_error_synthetic!(
            Errno::EISDIR,
            "Expected path to regular file name, but got '{src}', refusing."
        ));
    }
    let instantiated = instance
        .map(|i| {
            unit_name_replace_instance(&fname, i)
                .map_err(|e| log_error_errno!(e, "Failed to instantiate '{fname}' for '{i}'"))
        })
        .transpose()?;

    let (from, to) = match dep_type {
        Some(dep_type) => (
            format!("{}/{fname}", dn.as_deref().unwrap_or("..")),
            format!(
                "{dir}/{dst}.{dep_type}/{}",
                instantiated.as_ref().unwrap_or(&fname)
            ),
        ),
        None => (
            dn.map_or_else(|| fname.clone(), |d| format!("{d}/{fname}")),
            format!("{dir}/{dst}"),
        ),
    };
    symlink_unless_exists(&from, &to)
}

pub fn generator_add_symlink(dir: &str, dst: &str, dep_type: &str, src: &str) -> Result {
    generator_add_symlink_full(dir, dst, Some(dep_type), src, None)
}

pub fn log_setup_generator() {
    if invoked_by_systemd() {
        // The system manager waits for us, and the journal may be waiting for it.
        if std::env::var("SYSTEMD_SCOPE").is_ok_and(|s| s == "system") {
            log_set_prohibit_ipc(true);
        }
        log_set_target(LogTarget::JournalOrKmsg);
    } else {
        log_set_target(LogTarget::Auto);
    }
    log_parse_environment();
    let _ = log_open();
}

/// The directories that the manager passes: normal, early and late. A single one stands for all of them.
#[derive(Clone, Debug)]
pub struct GeneratorDirectories {
    pub dest: String,
    pub early: String,
    pub late: String,
}

impl GeneratorDirectories {
    pub fn from_args(args: &[OsString]) -> Result<Self> {
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        match args.as_slice() {
            [_, dest] => Ok(Self {
                dest: dest.clone(),
                early: dest.clone(),
                late: dest.clone(),
            }),
            [_, dest, early, late] => Ok(Self {
                dest: dest.clone(),
                early: early.clone(),
                late: late.clone(),
            }),
            _ => Err(log_error_synthetic!(
                Errno::EINVAL,
                "This program takes one or three arguments."
            )),
        }
    }
}

/// What comes first in the `run()` of a generator, C's DEFINE_MAIN_GENERATOR_FUNCTION().
#[expect(
    clippy::exit,
    reason = "C returns the errno from main() here, which makes it the exit status"
)]
pub fn generator_setup(args: &[OsString]) -> Result<GeneratorDirectories> {
    log_setup_generator();
    Ok(GeneratorDirectories::from_args(args).unwrap_or_else(|e| std::process::exit(-(e as i32))))
}

/// A unit file that is being written. As with stdio, errors while writing show up in `flush()`, and what was written is
/// in the file even if the caller gives up.
pub type UnitFile = BufWriter<File>;

/// Writes to a [`UnitFile`], whose `flush()` reports the errors.
#[macro_export]
macro_rules! unit_write {
    ($f:expr, $($arg:tt)+) => {{
        let _ = std::io::Write::write_fmt(&mut *$f, format_args!($($arg)+));
    }};
}

fn write_header(f: File) -> UnitFile {
    let mut f = BufWriter::new(f);
    unit_write!(
        &mut f,
        "# Automatically generated by {}\n\n",
        program_name()
    );
    f
}

/// Creates the unit file, and refuses to replace one. `source` is where a duplicate comes from.
pub fn generator_open_unit_file(
    dir: &str,
    source: Option<&str>,
    filename: &str,
) -> Result<UnitFile> {
    let p = path_join(&[dir, filename]);
    let f = File::options().write(true).create_new(true).open(&p).map_err(|e| match source {
        Some(source) if e.kind() == ErrorKind::AlreadyExists => log_error_synthetic!(
            Errno::EEXIST,
            "Failed to create unit file '{p}', as it already exists. Duplicate entry in '{source}'?"
        ),
        _ => log_error_errno!(e, "Failed to create unit file '{p}'"),
    })?;
    Ok(write_header(f))
}

/// A temporary file next to `dir`, with its path. The caller moves it to where it belongs.
pub fn generator_open_temporary_unit_file(dir: &str) -> Result<(UnitFile, String)> {
    let (f, p) = fopen_temporary(dir)
        .map_err(|e| log_error_errno!(e, "Failed to create temporary unit file in '{dir}'"))?;
    let _ = f.set_permissions(Permissions::from_mode(0o644));
    Ok((write_header(f), p))
}

/// `x-systemd.device-timeout=` says how long to wait for a device to show up. Returns whether it was there, and the other
/// options. Something wrong with it is no error, and leaves the options as far as they were understood.
pub fn generator_write_device_timeout(
    dir: &str,
    what: &str,
    opts: Option<&str>,
) -> Result<(bool, Option<String>)> {
    let names = ["comment=systemd.device-timeout", "x-systemd.device-timeout"];
    let found = match fstab_filter_options(opts, &names) {
        Ok(f) => f,
        Err(e) => {
            log_warning_errno!(e, "Failed to parse fstab options, ignoring");
            return Ok((false, None));
        }
    };
    let filtered = opts.map(|_| found.filtered.clone());
    if found.name.is_none() {
        return Ok((false, filtered));
    }
    let timeout = found.value().unwrap_or_default();
    if parse_sec_fix_0(timeout).is_err() {
        log_warning!("Failed to parse timeout for device '{what}', ignoring: {timeout}");
        return Ok((false, filtered));
    }
    let node = fstab_node_to_udev_node(what);
    if !is_device_path(&node) {
        log_warning!("'{node}' is not a device path, ignoring x-systemd.device-timeout= option.");
        return Ok((false, filtered));
    }
    let unit = unit_name_from_path(&node, ".device")
        .map_err(|e| log_error_errno!(e, "Failed to make unit name from device path '{node}'"))?;
    let data = format!(
        "# Automatically generated by {}\n# from supplied options \"{}\"\n\n[Unit]\nJobRunningTimeoutSec={timeout}",
        program_name(),
        opts.unwrap_or_default(),
    );
    write_drop_in(dir, &unit, Some(50), "device-timeout", &data)?;
    Ok((true, filtered))
}

/// The order after systemd-udevd.service is about shutdown: detaching waits for udev to release a cookie, so udevd must
/// not be gone by then.
pub fn generator_write_cryptsetup_unit_section(f: &mut UnitFile, source: Option<&str>) {
    unit_write!(
        f,
        "[Unit]\n\
         Description=Cryptography Setup for %I\n\
         Documentation=man:crypttab(5) man:systemd-cryptsetup-generator(8) man:systemd-cryptsetup@.service(8)\n"
    );
    if let Some(source) = source {
        unit_write!(f, "SourcePath={source}\n");
    }
    unit_write!(
        f,
        "\n\
         DefaultDependencies=no\n\
         After=cryptsetup-pre.target systemd-udevd-kernel.socket systemd-udevd.service systemd-tpm2-setup-early.service\n\
         Before=blockdev@dev-mapper-%i.target\n\
         Wants=blockdev@dev-mapper-%i.target\n\
         IgnoreOnIsolate=true\n"
    );
}

fn escape_or_empty(s: Option<&str>) -> String {
    s.map(specifier_escape).unwrap_or_default()
}

/// The program has timeouts of its own. The keyring is shared for cached keys, and Argon2 needs a lot of memory.
pub fn generator_write_cryptsetup_service_section(
    f: &mut UnitFile,
    name: &str,
    what: &str,
    key_file: Option<&str>,
    options: Option<&str>,
) {
    let name = specifier_escape(name);
    unit_write!(
        f,
        "\n\
         [Service]\n\
         Type=oneshot\n\
         RemainAfterExit=yes\n\
         TimeoutSec=infinity\n\
         KeyringMode=shared\n\
         OOMScoreAdjust=500\n\
         ImportCredential=cryptsetup.*\n\
         ExecStart={SYSTEMD_CRYPTSETUP_PATH} attach '{name}' '{}' '{}' '{}'\n\
         ExecStop={SYSTEMD_CRYPTSETUP_PATH} detach '{name}'\n",
        specifier_escape(what),
        escape_or_empty(key_file),
        escape_or_empty(options),
    );
}

/// See `generator_write_cryptsetup_unit_section()` about udevd.
pub fn generator_write_veritysetup_unit_section(f: &mut UnitFile, source: Option<&str>) {
    unit_write!(
        f,
        "[Unit]\n\
         Description=Integrity Protection Setup for %I\n\
         Documentation=man:veritytab(5) man:systemd-veritysetup-generator(8) man:systemd-veritysetup@.service(8)\n"
    );
    if let Some(source) = source {
        unit_write!(f, "SourcePath={source}\n");
    }
    unit_write!(
        f,
        "DefaultDependencies=no\n\
         IgnoreOnIsolate=true\n\
         After=veritysetup-pre.target systemd-udevd-kernel.socket systemd-udevd.service\n\
         Before=blockdev@dev-mapper-%i.target\n\
         Wants=blockdev@dev-mapper-%i.target\n"
    );
}

pub fn generator_write_veritysetup_service_section(
    f: &mut UnitFile,
    name: &str,
    data_what: &str,
    hash_what: &str,
    roothash: Option<&str>,
    options: Option<&str>,
) {
    let name = specifier_escape(name);
    let roothash = roothash.map(specifier_escape);
    unit_write!(
        f,
        "\n\
         [Service]\n\
         Type=oneshot\n\
         RemainAfterExit=yes\n\
         ExecStart={SYSTEMD_VERITYSETUP_PATH} attach '{name}' '{}' '{}' '{}' '{}'\n\
         ExecStop={SYSTEMD_VERITYSETUP_PATH} detach '{name}'\n",
        specifier_escape(data_what),
        specifier_escape(hash_what),
        empty_to_dash(roothash.as_deref()),
        escape_or_empty(options),
    );
}

/// A drop-in for `src` with an ordering dependency on `dst`, into which `instance` is inserted if there is one.
fn generator_add_ordering(
    dir: &str,
    src: &str,
    order: &str,
    dst: &str,
    instance: Option<&str>,
) -> Result {
    let to = match instance {
        Some(i) => unit_name_replace_instance(dst, i)
            .map_err(|e| log_error_errno!(e, "Failed to instantiate '{dst}' for '{i}'"))?,
        None => dst.to_owned(),
    };
    let p = path_join(&[dir, &format!("{src}.d/50-order-{to}.conf")]);
    let _ = mkdir_parents_label(&p, 0o755);
    let f = File::options()
        .write(true)
        .create_new(true)
        .open(&p)
        .map_err(|e| log_error_errno!(e, "Failed to create '{p}'"))?;
    let mut f = write_header(f);
    unit_write!(&mut f, "[Unit]\n{order}={to}\n");
    f.flush()
        .map_err(|e| log_error_errno!(e, "Failed to write drop-in '{p}'"))
}

fn generator_unit_name_from_path(path: &str, suffix: &str) -> Result<String> {
    unit_name_from_path(path, suffix)
        .map_err(|e| log_error_errno!(e, "Failed to make unit name from path '{path}'"))
}

fn generator_unit_name_path_escape(path: &str) -> Result<String> {
    unit_name_path_escape(path).map_err(|e| log_error_errno!(e, "Failed to escape path '{path}'"))
}

/// systemd-fsck-root.service and systemd-fsck-usr.service for the initrd. Those we ship check what is below / and
/// /usr/, which is /sysroot/ and /sysusr/usr/ there.
fn write_fsck_sysroot_service(
    unit: &str,
    dir: &str,
    what: &str,
    extra_after: Option<&str>,
) -> Result {
    let escaped = specifier_escape(what);
    let device = unit_name_from_path(what, ".device")
        .map_err(|e| log_error_errno!(e, "Failed to convert device \"{what}\" to unit name"))?;
    let mut f = generator_open_unit_file(dir, None, unit)?;
    unit_write!(
        &mut f,
        "[Unit]\n\
         Description=File System Check on {escaped}\n\
         Documentation=man:{unit}(8)\n\
         \n\
         DefaultDependencies=no\n\
         BindsTo={device}\n\
         Conflicts=shutdown.target\n\
         After={}local-fs-pre.target {device}\n\
         Before=shutdown.target\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         RemainAfterExit=yes\n\
         ExecStart={SYSTEMD_FSCK_PATH} {}\n\
         TimeoutSec=infinity\n\
         ImportCredential=fsck.*\n",
        extra_after.map(|a| format!("{a} ")).unwrap_or_default(),
        cescape(&escaped),
    );
    f.flush()
        .map_err(|e| log_error_errno!(e, "Failed to write unit {unit}"))
}

/// Dependencies of a mount unit on its file system check, if there is anything to check.
pub fn generator_write_fsck_deps(
    f: &mut UnitFile,
    dir: &str,
    what: &str,
    where_: &str,
    fstype: Option<&str>,
    options: Option<&str>,
) -> Result {
    // Early, for the sake of the messages.
    if in_initrd() && (path_equal(where_, "/") || path_equal(where_, "/usr")) {
        log_debug!("Skipping fsck for {where_} in initrd.");
        return Ok(());
    }
    if let Some(fstype) = fstype {
        if !fstype_is_blockdev_backed(fstype) {
            log_debug!("Skipping file system check for non-block based file system '{what}'.");
            return Ok(());
        }
        if fstype_is_ro(fstype) {
            log_debug!("Skipping file system check for read-only file system '{what}'.");
            return Ok(());
        }
    }
    if fstab_test_option(options, &["bind", "rbind"]) {
        log_debug!("Skipping file system check for bind mount of '{what}'.");
        return Ok(());
    }
    if !is_device_path(what) {
        log_debug!("Checking was requested for \"{what}\", but it is not a device.");
        return Ok(());
    }
    // A missing program is as good as a check.
    if let Some(fstype) = fstype.filter(|t| !t.is_empty() && *t != "auto") {
        match fsck_exists_for_fstype(fstype) {
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Checking was requested for {what}, but couldn't detect if fsck.{fstype} may be used, proceeding"
                );
            }
            Ok(false) => {
                log_debug!("Checking was requested for {what}, but fsck.{fstype} does not exist.");
                return Ok(());
            }
            Ok(true) => {}
        }
    } else {
        match fsck_exists() {
            Err(e) => {
                log_warning_errno!(
                    e,
                    "Checking was requested for {what}, but couldn't detect if the fsck command may be used, proceeding"
                );
            }
            Ok(false) => {
                log_debug!(
                    "Checking was requested for {what}, but the fsck command does not exist."
                );
                return Ok(());
            }
            Ok(true) => {}
        }
    }

    if path_equal(where_, "/") {
        // For boots without an initrd, where the root file system is checked while it is mounted already. The
        // order is reversed then, hence this unit instead of systemd-fsck@.service.
        return symlink_unless_exists(
            &format!("{SYSTEM_DATA_UNIT_DIR}/{SPECIAL_FSCK_ROOT_SERVICE}"),
            &format!("{dir}/{SPECIAL_LOCAL_FS_TARGET}.wants/{SPECIAL_FSCK_ROOT_SERVICE}"),
        );
    }
    let (dep, fsck) = if in_initrd() && path_equal(where_, "/sysroot") {
        write_fsck_sysroot_service(
            SPECIAL_FSCK_ROOT_SERVICE,
            dir,
            what,
            Some(SPECIAL_INITRD_ROOT_DEVICE_TARGET),
        )?;
        ("Requires", SPECIAL_FSCK_ROOT_SERVICE.to_owned())
    } else if in_initrd() && path_equal(where_, "/sysusr/usr") {
        write_fsck_sysroot_service(SPECIAL_FSCK_USR_SERVICE, dir, what, None)?;
        ("Requires", SPECIAL_FSCK_USR_SERVICE.to_owned())
    } else {
        // With Requires= /usr/ would have to be unmounted when the fsck service is shut down.
        let dep = if path_equal(where_, "/usr") {
            "Wants"
        } else {
            "Requires"
        };
        let fsck = unit_name_from_path_instance("systemd-fsck", what, ".service")
            .map_err(|e| log_error_errno!(e, "Failed to create fsck service name"))?;
        (dep, fsck)
    };
    unit_write!(f, "{dep}={fsck}\nAfter={fsck}\n");
    Ok(())
}

/// Turns the timeout in the option `filter` into `unit_setting=`.
pub fn generator_write_unit_timeout(
    f: &mut UnitFile,
    where_: &str,
    opts: Option<&str>,
    filter: &[&str],
    unit_setting: &str,
) -> Result {
    let found = fstab_filter_options(opts, filter)
        .map_err(|e| log_error_errno!(e, "Failed to parse options for '{where_}'"))?;
    if found.name.is_none() {
        return Ok(());
    }
    let timeout = found.value().unwrap_or_default();
    match parse_sec_fix_0(timeout) {
        Ok(u) => unit_write!(f, "{unit_setting}={}\n", format_timespan(u, 0)),
        Err(e) => {
            log_warning_errno!(
                e,
                "Failed to parse timeout '{timeout}' for '{where_}', ignoring"
            );
        }
    }
    Ok(())
}

pub fn generator_write_mount_timeout(f: &mut UnitFile, where_: &str, opts: Option<&str>) -> Result {
    generator_write_unit_timeout(f, where_, opts, &["x-systemd.mount-timeout"], "TimeoutSec")
}

/// `_netdev` puts the device after the network. Without a device, as for NFS, the option of the mount unit is enough.
pub fn generator_write_network_device_deps(
    dir: &str,
    what: &str,
    where_: Option<&str>,
    opts: Option<&str>,
) -> Result {
    if where_.is_some_and(|w| fstab_is_extrinsic(w, opts)) || !fstab_test_option(opts, &["_netdev"])
    {
        return Ok(());
    }
    let node = fstab_node_to_udev_node(what);
    if !is_device_path(&node) {
        return Ok(());
    }
    let unit = unit_name_from_path(&node, ".device")
        .map_err(|e| log_error_errno!(e, "Failed to make unit name from path \"{node}\""))?;
    // As mount_add_default_dependencies() of the manager does it.
    let data = format!(
        "# Automatically generated by {}\n\n\
         [Unit]\n\
         After={SPECIAL_NETWORK_ONLINE_TARGET} {SPECIAL_NETWORK_TARGET}\n\
         Wants={SPECIAL_NETWORK_ONLINE_TARGET}\n",
        program_name()
    );
    write_drop_in(dir, &unit, Some(50), "netdev-dependencies", &data)
}

pub fn generator_write_initrd_root_device_deps(dir: &str, what: &str) -> Result {
    let unit = unit_name_from_path(what, ".device")
        .map_err(|e| log_error_errno!(e, "Failed to make unit name from path \"{what}\""))?;
    let data = format!(
        "# Automatically generated by {}\n\n[Unit]\nRequires={unit}\nAfter={unit}",
        program_name()
    );
    write_drop_in(
        dir,
        SPECIAL_INITRD_ROOT_DEVICE_TARGET,
        Some(50),
        "root-device",
        &data,
    )
}

fn device_to_format(what: &str) -> Result<String> {
    let node = fstab_node_to_udev_node(what);
    if is_device_path(&node) {
        return Ok(node);
    }
    Err(log_error_synthetic!(
        Errno::EINVAL,
        "Cannot format something that is not a device node: {node}"
    ))
}

fn make_unit_instance(prefix: &str, node: &str) -> Result<String> {
    unit_name_from_path_instance(prefix, node, ".service")
        .map_err(|e| log_error_errno!(e, "Failed to make unit instance name from path \"{node}\""))
}

pub fn generator_hook_up_mkswap(dir: &str, what: &str) -> Result {
    let node = device_to_format(what)?;
    let unit = make_unit_instance("systemd-mkswap", &node)?;
    let where_unit = unit_name_from_path(what, ".swap")
        .map_err(|e| log_error_errno!(e, "Failed to make unit name from path \"{what}\""))?;
    let mut f = generator_open_unit_file(dir, None, &unit)?;
    unit_write!(
        &mut f,
        "[Unit]\n\
         Description=Make Swap on %f\n\
         Documentation=man:systemd-mkswap@.service(8)\n\
         \n\
         DefaultDependencies=no\n\
         BindsTo=%i.device\n\
         After=%i.device\n\
         Before={where_unit}\n\
         Conflicts=shutdown.target\n\
         Before=shutdown.target\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         RemainAfterExit=yes\n\
         ExecStart={SYSTEMD_MAKEFS_PATH} swap {}\n\
         TimeoutSec=infinity\n",
        cescape(&node),
    );
    f.flush()
        .map_err(|e| log_error_errno!(e, "Failed to write unit {unit}"))?;
    generator_add_symlink(dir, &where_unit, "requires", &unit)
}

pub fn generator_hook_up_mkfs(dir: &str, what: &str, where_: &str, fstype: Option<&str>) -> Result {
    let node = device_to_format(what)?;
    let Some(fstype) = fstype.filter(|t| *t != "auto") else {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Cannot format partition {node}, filesystem type is not specified"
        ));
    };
    let unit = make_unit_instance("systemd-makefs", &node)?;
    // It is not known whether there will be a check, so go before both the check and the mount unit.
    let fsck_unit = if in_initrd() && path_equal(where_, "/sysroot") {
        SPECIAL_FSCK_ROOT_SERVICE
    } else if in_initrd() && path_equal(where_, "/sysusr/usr") {
        SPECIAL_FSCK_USR_SERVICE
    } else {
        "systemd-fsck@%i.service"
    };
    let where_unit = unit_name_from_path(where_, ".mount")
        .map_err(|e| log_error_errno!(e, "Failed to make unit name from path \"{where_}\""))?;
    let mut f = generator_open_unit_file(dir, None, &unit)?;
    unit_write!(
        &mut f,
        "[Unit]\n\
         Description=Make File System on %f\n\
         Documentation=man:systemd-makefs@.service(8)\n\
         \n\
         DefaultDependencies=no\n\
         BindsTo=%i.device\n\
         After=%i.device\n\
         Before={fsck_unit} {where_unit}\n\
         Conflicts=shutdown.target\n\
         Before=shutdown.target\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         RemainAfterExit=yes\n\
         ExecStart={SYSTEMD_MAKEFS_PATH} {fstype} {}\n\
         TimeoutSec=infinity\n",
        cescape(&node),
    );
    f.flush()
        .map_err(|e| log_error_errno!(e, "Failed to write unit {unit}"))?;
    generator_add_symlink(dir, &where_unit, "requires", &unit)
}

/// Lets the mount unit of `where_` pull in the service for it, and puts the service before `target`.
fn hook_up_service(
    dir: &str,
    where_: &str,
    target: Option<&str>,
    root_service: &str,
    service: &str,
) -> Result {
    let where_unit = generator_unit_name_from_path(where_, ".mount")?;
    let (unit, instance) = if empty_or_root(Some(where_)) {
        (root_service, None)
    } else {
        (service, Some(generator_unit_name_path_escape(where_)?))
    };
    if let Some(target) = target {
        generator_add_ordering(dir, target, "After", unit, instance.as_deref())?;
    }
    generator_add_symlink_full(
        dir,
        &where_unit,
        Some("wants"),
        &format!("{SYSTEM_DATA_UNIT_DIR}/{unit}"),
        instance.as_deref(),
    )
}

pub fn generator_hook_up_growfs(dir: &str, where_: &str, target: Option<&str>) -> Result {
    hook_up_service(
        dir,
        where_,
        target,
        SPECIAL_GROWFS_ROOT_SERVICE,
        SPECIAL_GROWFS_SERVICE,
    )
}

pub fn generator_hook_up_pcrfs(dir: &str, where_: &str, target: Option<&str>) -> Result {
    hook_up_service(
        dir,
        where_,
        target,
        SPECIAL_PCRFS_ROOT_SERVICE,
        SPECIAL_PCRFS_SERVICE,
    )
}

/// Not for the root file system: we already run from it, so it is too late to validate it.
pub fn generator_hook_up_validatefs(dir: &str, where_: &str, target: Option<&str>) -> Result {
    if empty_or_root(Some(where_)) {
        return Ok(());
    }
    hook_up_service(
        dir,
        where_,
        target,
        SPECIAL_VALIDATEFS_SERVICE,
        SPECIAL_VALIDATEFS_SERVICE,
    )
}

/// Returns whether quotas will be checked. File systems that do it themselves are none of our business.
pub fn generator_hook_up_quotacheck(
    dir: &str,
    what: &str,
    where_: &str,
    target: Option<&str>,
    fstype: Option<&str>,
) -> Result<bool> {
    let Some(fstype) = fstype.filter(|t| !t.is_empty() && *t != "auto") else {
        log_warning!("Couldn't determine filesystem type for {what}, quota cannot be activated");
        return Err(Errno::EOPNOTSUPP);
    };
    if fstype_has_internal_quota(fstype) {
        log_debug!(
            "{fstype} handles quotas internally, skipping quotacheck/quotaon setup for {what}"
        );
        return Ok(false);
    }
    if !fstype_needs_quota(fstype) {
        log_warning!("Quota was requested for {what}, but not supported, ignoring: {fstype}");
        return Err(Errno::EOPNOTSUPP);
    }
    hook_up_quota_service(
        dir,
        where_,
        target,
        SPECIAL_QUOTACHECK_ROOT_SERVICE,
        SPECIAL_QUOTACHECK_SERVICE,
    )?;
    Ok(true)
}

/// The service of the root file system is not for its mount unit, but for local-fs.target.
fn hook_up_quota_service(
    dir: &str,
    where_: &str,
    target: Option<&str>,
    root_service: &str,
    service: &str,
) -> Result {
    if path_equal(where_, "/") {
        return generator_add_symlink(
            dir,
            SPECIAL_LOCAL_FS_TARGET,
            "wants",
            &format!("{SYSTEM_DATA_UNIT_DIR}/{root_service}"),
        );
    }
    hook_up_service(dir, where_, target, service, service)
}

pub fn generator_hook_up_quotaon(dir: &str, where_: &str, target: Option<&str>) -> Result {
    hook_up_quota_service(
        dir,
        where_,
        target,
        SPECIAL_QUOTAON_ROOT_SERVICE,
        SPECIAL_QUOTAON_SERVICE,
    )
}

pub fn generator_enable_remount_fs_service(dir: &str) -> Result {
    generator_add_symlink(
        dir,
        SPECIAL_LOCAL_FS_TARGET,
        "wants",
        &format!("{SYSTEM_DATA_UNIT_DIR}/{SPECIAL_REMOUNT_FS_SERVICE}"),
    )
}

pub fn generator_write_blockdev_dependency(f: &mut UnitFile, what: &str) -> Result {
    if path_startswith(what, "/dev/").is_none() {
        return Ok(());
    }
    let escaped = unit_name_path_escape(what)
        .map_err(|e| log_error_errno!(e, "Failed to escape device node path {what}"))?;
    unit_write!(f, "After=blockdev@{escaped}.target\n");
    Ok(())
}

pub fn generator_soft_rebooted() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| {
        secure_getenv("SYSTEMD_SOFT_REBOOTS_COUNT").is_some_and(|e| match safe_atou(&e) {
            Ok(u) => u > 0,
            Err(e) => {
                log_debug_errno!(
                    e,
                    "Failed to parse $SYSTEMD_SOFT_REBOOTS_COUNT, assuming the system hasn't soft-rebooted"
                );
                false
            }
        })
    })
}

/// What `root=` and its relatives say about finding partitions automatically. The variants with "Force" ignore
/// factory reset mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GptAutoRoot {
    /// Set to something else.
    #[default]
    Off,
    On,
    Force,
    Dissect,
    DissectForce,
}

pub fn parse_gpt_auto_root(switch_name: &str, value: &str) -> GptAutoRoot {
    let (how, respect, mode) = match value {
        "gpt-auto" => ("", "respecting", GptAutoRoot::On),
        "gpt-auto-force" => ("", "ignoring", GptAutoRoot::Force),
        "dissect" => (
            " via full image dissection",
            "respecting",
            GptAutoRoot::Dissect,
        ),
        "dissect-force" => (
            " via full image dissection",
            "ignoring",
            GptAutoRoot::DissectForce,
        ),
        "off" => {
            log_debug!(
                "Disabling partition auto-detection, {switch_name} handling is explicitly turned off."
            );
            return GptAutoRoot::Off;
        }
        _ => {
            log_debug!(
                "Disabling partition auto-detection, {switch_name} is neither unset, nor set to 'gpt-auto', 'gpt-auto-force', 'dissect' or 'dissect-force'."
            );
            return GptAutoRoot::Off;
        }
    };
    log_debug!(
        "Enabling partition auto-detection{how} ({respect} factory reset mode), {switch_name} is explicitly set to '{value}'."
    );
    mode
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_symlink() {
        let dir = std::env::temp_dir().join(format!("generator-test-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let d = dir.to_str().unwrap();
        let link = |name: &str| {
            std::fs::read_link(dir.join(name))
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        };

        for _ in 0..2 {
            generator_add_symlink(d, "a.target", "wants", "/usr/lib/systemd/system/b.service")
                .unwrap();
        }
        assert_eq!(
            link("a.target.wants/b.service"),
            "/usr/lib/systemd/system/b.service"
        );
        generator_add_symlink(d, "a.target", "requires", "c.service").unwrap();
        assert_eq!(link("a.target.requires/c.service"), "../c.service");
        generator_add_symlink_full(d, "a.target", Some("wants"), "d@.service", Some("x")).unwrap();
        assert_eq!(link("a.target.wants/d@x.service"), "../d@.service");
        generator_add_symlink_full(d, "e.service", None, "c.service", None).unwrap();
        assert_eq!(link("e.service"), "c.service");
        assert_eq!(
            generator_add_symlink(d, "a.target", "wants", "/usr/"),
            Err(Errno::EISDIR)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A directory of our own, with functions to look at what is in it.
    struct Dir(String);

    impl Dir {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("generator-{name}-{}", std::process::id()));
            std::fs::create_dir(&d).unwrap();
            Self(d.to_str().unwrap().to_owned())
        }
        fn link(&self, name: &str) -> String {
            let l = std::fs::read_link(format!("{}/{name}", self.0)).unwrap();
            l.to_str().unwrap().to_owned()
        }
        /// Without the line that names the program.
        fn read(&self, name: &str) -> String {
            let s = std::fs::read_to_string(format!("{}/{name}", self.0)).unwrap();
            s.split_once("\n\n").unwrap().1.to_owned()
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn services_for_mount_units() {
        let d = Dir::new("hooks");
        generator_hook_up_growfs(&d.0, "/", Some("local-fs.target")).unwrap();
        generator_hook_up_growfs(&d.0, "/srv/x y", Some("local-fs.target")).unwrap();
        assert_eq!(
            d.link("-.mount.wants/systemd-growfs-root.service"),
            "/usr/lib/systemd/system/systemd-growfs-root.service"
        );
        assert_eq!(
            d.link("srv-x\\x20y.mount.wants/systemd-growfs@srv-x\\x20y.service"),
            "/usr/lib/systemd/system/systemd-growfs@.service"
        );
        assert_eq!(
            d.read("local-fs.target.d/50-order-systemd-growfs@srv-x\\x20y.service.conf"),
            "[Unit]\nAfter=systemd-growfs@srv-x\\x20y.service\n"
        );

        generator_hook_up_validatefs(&d.0, "/", None).unwrap();
        generator_hook_up_validatefs(&d.0, "/boot", None).unwrap();
        d.link("boot.mount.wants/systemd-validatefs@boot.service");
        assert!(
            !std::fs::exists(format!(
                "{}/-.mount.wants/systemd-validatefs@-.service",
                d.0
            ))
            .unwrap()
        );

        generator_hook_up_quotaon(&d.0, "/", None).unwrap();
        assert_eq!(
            d.link("local-fs.target.wants/quotaon-root.service"),
            "/usr/lib/systemd/system/quotaon-root.service"
        );
        let check = |fstype| generator_hook_up_quotacheck(&d.0, "/dev/a", "/a", None, fstype);
        assert_eq!(check(Some("ext4")), Ok(true));
        d.link("a.mount.wants/systemd-quotacheck@a.service");
        assert_eq!(check(Some("xfs")), Ok(false));
        assert_eq!(check(Some("vfat")), Err(Errno::EOPNOTSUPP));
        assert_eq!(check(None), Err(Errno::EOPNOTSUPP));
    }

    #[test]
    fn formatting() {
        let d = Dir::new("mkfs");
        generator_hook_up_mkfs(&d.0, "LABEL=a", "/a", Some("ext4")).unwrap();
        let unit = "systemd-makefs@dev-disk-by\\x2dlabel-a.service";
        assert_eq!(
            d.link(&format!("a.mount.requires/{unit}")),
            format!("../{unit}")
        );
        let text = d.read(unit);
        assert!(text.contains("Before=systemd-fsck@%i.service a.mount\n"));
        assert!(
            text.contains("ExecStart=/usr/lib/systemd/systemd-makefs ext4 /dev/disk/by-label/a\n")
        );
        // It exists already.
        assert!(generator_hook_up_mkfs(&d.0, "LABEL=a", "/a", Some("ext4")).is_err());
        assert_eq!(
            generator_hook_up_mkfs(&d.0, "LABEL=b", "/b", Some("auto")),
            Err(Errno::EINVAL)
        );
        assert_eq!(
            generator_hook_up_mkswap(&d.0, "/swapfile"),
            Err(Errno::EINVAL)
        );
        generator_hook_up_mkswap(&d.0, "/dev/b").unwrap();
        assert!(
            d.read("systemd-mkswap@dev-b.service")
                .contains("Before=dev-b.swap\n")
        );
    }

    #[test]
    fn dependencies() {
        let d = Dir::new("deps");
        let mut f = generator_open_unit_file(&d.0, None, "a.mount").unwrap();
        generator_write_blockdev_dependency(&mut f, "/dev/a").unwrap();
        generator_write_blockdev_dependency(&mut f, "/srv/a").unwrap();
        generator_write_mount_timeout(&mut f, "/a", Some("ro,x-systemd.mount-timeout=90")).unwrap();
        generator_write_mount_timeout(&mut f, "/a", Some("ro")).unwrap();
        generator_write_mount_timeout(&mut f, "/a", Some("x-systemd.mount-timeout=0")).unwrap();
        f.flush().unwrap();
        assert_eq!(
            d.read("a.mount"),
            "After=blockdev@dev-a.target\nTimeoutSec=1min 30s\nTimeoutSec=infinity\n"
        );
        generator_write_network_device_deps(&d.0, "/dev/a", Some("/a"), Some("_netdev")).unwrap();
        generator_write_network_device_deps(&d.0, "host:/a", Some("/a"), Some("_netdev")).unwrap();
        assert_eq!(
            d.read("dev-a.device.d/50-netdev-dependencies.conf"),
            "[Unit]\nAfter=network-online.target network.target\nWants=network-online.target\n"
        );
    }

    #[test]
    fn gpt_auto_root() {
        let parse = |v| parse_gpt_auto_root("root=", v);
        assert_eq!(parse("gpt-auto"), GptAutoRoot::On);
        assert_eq!(parse("gpt-auto-force"), GptAutoRoot::Force);
        assert_eq!(parse("dissect"), GptAutoRoot::Dissect);
        assert_eq!(parse("dissect-force"), GptAutoRoot::DissectForce);
        assert_eq!(parse("off"), GptAutoRoot::Off);
        assert_eq!(parse("/dev/sda1"), GptAutoRoot::Off);
    }
}
