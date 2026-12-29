//! systemd-fstab-generator: `src/fstab-generator/fstab-generator.c`
//!
//! Turns fstab, that of the initrd and that of the host, into mount, automount and swap units, and so it does with what
//! the kernel command line and credentials say about file systems. As systemd-sysroot-fstab-check it has the manager
//! of the initrd reload if the host's fstab has something for it.

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libselinux.so.1";
}

use std::cell::OnceCell;
use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

use nix::unistd::{AccessFlags, access};
use sd_basic::argv_util::invoked_as;
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::creds_util::read_credential_with_decryption;
use sd_basic::efi_loader::efi_measured_os;
use sd_basic::env_util::secure_getenv_bool;
use sd_basic::errno::errno_of;
use sd_basic::extract_word::{ExtractFlags, extract_many_words};
use sd_basic::fstab_util::{
    fstab_filter_options, fstab_filter_options_values, fstab_is_bind, fstab_node_to_udev_node,
    fstab_path, fstab_set_enabled, fstab_test_option, fstab_test_yes_no_option,
};
use sd_basic::in_addr_util::in_addr_from_string;
use sd_basic::initrd_util::in_initrd;
use sd_basic::libmount_util::{MountFs, parse_fstab_data};
use sd_basic::log::{LOG_ERR, LOG_WARNING, log_setup};
use sd_basic::mount_setup::{mount_point_ignore, mount_point_is_api};
use sd_basic::mountpoint_util::{TMPFS_LIMITS_VAR, fstype_is_network};
use sd_basic::parse_util::parse_boolean;
use sd_basic::path_util::{
    is_device_path, is_path, path_equal, path_in_set, path_is_absolute, path_is_valid, path_join,
    path_simplify, path_startswith,
};
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_parse, proc_cmdline_value_missing};
use sd_basic::special::{
    SPECIAL_INITRD_FS_TARGET, SPECIAL_INITRD_ROOT_FS_TARGET, SPECIAL_INITRD_USR_FS_TARGET,
    SPECIAL_LOCAL_FS_TARGET, SPECIAL_REMOTE_FS_TARGET, SPECIAL_SWAP_TARGET,
    SPECIAL_VOLATILE_ROOT_SERVICE,
};
use sd_basic::specifier::{specifier_escape, specifier_escape_strv};
use sd_basic::stat_util::path_is_read_only_fs;
use sd_basic::string_util::{empty_to_null, strextend_with_separator, strna, yes_no};
use sd_basic::unit_name::{UnitNameMangle, unit_name_from_path, unit_name_mangle_with_suffix};
use sd_basic::virt::{Virtualization, detect_container};
use sd_basic::volatile_util::VolatileMode;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno_field, log_info,
    log_warning, log_warning_errno,
};
use sd_bus::bus_util::bus_connect_system_systemd;
use sd_bus_shared::bus_locator::{BUS_SYSTEMD_MGR, bus_call_method};
use sd_bus_shared::bus_unit_util::bus_service_manager_reload;
use sd_shared::generator::{
    GeneratorDirectories, GptAutoRoot, SYSTEM_DATA_UNIT_DIR, UnitFile, generator_add_symlink,
    generator_enable_remount_fs_service, generator_hook_up_growfs, generator_hook_up_mkfs,
    generator_hook_up_mkswap, generator_hook_up_pcrfs, generator_hook_up_quotacheck,
    generator_hook_up_quotaon, generator_hook_up_validatefs, generator_open_unit_file,
    generator_write_blockdev_dependency, generator_write_device_timeout, generator_write_fsck_deps,
    generator_write_initrd_root_device_deps, generator_write_mount_timeout,
    generator_write_network_device_deps, generator_write_unit_timeout, log_setup_generator,
    parse_gpt_auto_root,
};
use sd_shared::main_func::main_function;
use sd_shared::{log_error_synthetic, unit_write};

const PROC_CMDLINE: &str = "/proc/cmdline";

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct MountPointFlags: u32 {
        const NOAUTO = 1 << 0;
        const NOFAIL = 1 << 1;
        const AUTOMOUNT = 1 << 2;
        const MAKEFS = 1 << 3;
        const GROWFS = 1 << 4;
        const RW_ONLY = 1 << 5;
        const PCRFS = 1 << 6;
        const QUOTA = 1 << 7;
        const VALIDATEFS = 1 << 8;
    }
}

/// One line of a fstab.
#[derive(Clone, Copy)]
struct Entry<'a> {
    source: &'a str,
    what: &'a str,
    /// Swap has none.
    where_: Option<&'a str>,
    fstype: &'a str,
    options: Option<&'a str>,
    /// -1 for the default
    passno: i32,
}

impl<'a> Entry<'a> {
    fn new(source: &'a str, fs: &'a MountFs) -> Self {
        Self {
            source,
            what: &fs.source,
            where_: Some(&fs.target),
            fstype: &fs.fstype,
            options: Some(&fs.user_options),
            passno: fs.passno,
        }
    }
}

/// From the kernel command line.
struct Mount {
    for_initrd: bool,
    what: String,
    where_: Option<String>,
    fstype: String,
    options: Option<String>,
}

impl Mount {
    fn new(
        for_initrd: bool,
        what: String,
        where_: Option<String>,
        fstype: Option<String>,
        options: Option<String>,
    ) -> Self {
        let fstype = fstype.filter(|t| !t.is_empty()).unwrap_or("auto".into());
        Self {
            for_initrd,
            what,
            where_: where_.filter(|_| fstype != "swap"),
            fstype,
            options,
        }
    }

    /// `mount_array_add()`: WHAT:WHERE[:FSTYPE[:OPTIONS]]
    fn parse(for_initrd: bool, s: &str) -> Result<Self> {
        match split_colons(s)? {
            [Some(what), Some(where_), fstype, options] => {
                Ok(Self::new(for_initrd, what, Some(where_), fstype, options))
            }
            _ => Err(Errno::EINVAL),
        }
    }

    /// `mount_array_add_swap()`: WHAT[:OPTIONS]
    fn parse_swap(for_initrd: bool, s: &str) -> Result<Self> {
        match split_colons(s)? {
            [Some(what), options] => Ok(Self::new(
                for_initrd,
                what,
                None,
                Some("swap".into()),
                options,
            )),
            _ => Err(Errno::EINVAL),
        }
    }
}

fn split_colons<const N: usize>(s: &str) -> Result<[Option<String>; N]> {
    let mut p = Some(s);
    let flags = ExtractFlags::CUNESCAPE | ExtractFlags::DONT_COALESCE_SEPARATORS;
    let words = extract_many_words(&mut p, Some(":"), flags)?;
    if p.is_none_or(str::is_empty) {
        Ok(words)
    } else {
        Err(Errno::EINVAL)
    }
}

fn write_options(f: &mut UnitFile, options: Option<&str>) {
    if let Some(options) = options.filter(|o| !o.is_empty() && *o != "defaults") {
        unit_write!(f, "Options={}\n", specifier_escape(options));
    }
}

fn write_what(f: &mut UnitFile, what: &str) {
    unit_write!(f, "What={}\n", specifier_escape(what));
}

fn mount_is_network(fstype: &str, options: Option<&str>) -> bool {
    fstab_test_option(options, &["_netdev"]) || fstype_is_network(fstype)
}

fn mount_in_initrd(where_: Option<&str>, options: Option<&str>, accept_root: bool) -> bool {
    fstab_test_option(options, &["x-initrd.mount"])
        || where_.is_some_and(|w| path_equal(w, "/usr") || accept_root && path_equal(w, "/"))
}

fn write_dependency(
    f: &mut UnitFile,
    where_: &str,
    opts: Option<&str>,
    filter: &str,
    unit_settings: &[&str],
) -> Result {
    let found = fstab_filter_options_values(opts, &[filter])
        .map_err(|e| log_error_errno!(e, "Failed to parse options for '{where_}'"))?;
    if found.name.is_none() {
        return Ok(());
    }
    let mut units = Vec::new();
    for s in &found.values {
        let unit = unit_name_mangle_with_suffix(
            s,
            Some("as dependency"),
            UnitNameMangle::empty(),
            ".mount",
        )
        .map_err(|e| {
            log_error_errno!(e, "Failed to generate dependency unit name for '{where_}'")
        })?;
        units.push(unit);
    }
    for setting in unit_settings {
        unit_write!(f, "{setting}={}\n", units.join(" "));
    }
    Ok(())
}

fn write_mounts_for(
    f: &mut UnitFile,
    where_: &str,
    opts: Option<&str>,
    filter: &str,
    unit_setting: &str,
) -> Result {
    let found = fstab_filter_options_values(opts, &[filter])
        .map_err(|e| log_error_errno!(e, "Failed to parse options for '{where_}'"))?;
    if found.name.is_some() {
        let paths = specifier_escape_strv(&found.values);
        unit_write!(f, "{unit_setting}={}\n", paths.join(" "));
    }
    Ok(())
}

fn write_extra_dependencies(f: &mut UnitFile, where_: &str, opts: Option<&str>) -> Result {
    if opts.is_none_or(str::is_empty) {
        return Ok(());
    }
    write_dependency(f, where_, opts, "x-systemd.after", &["After"])?;
    write_dependency(
        f,
        where_,
        opts,
        "x-systemd.requires",
        &["Requires", "After"],
    )?;
    write_dependency(f, where_, opts, "x-systemd.wants", &["Wants", "After"])?;
    write_dependency(f, where_, opts, "x-systemd.before", &["Before"])?;
    write_mounts_for(
        f,
        where_,
        opts,
        "x-systemd.requires-mounts-for",
        "RequiresMountsFor",
    )?;
    write_mounts_for(
        f,
        where_,
        opts,
        "x-systemd.wants-mounts-for",
        "WantsMountsFor",
    )
}

/// Returns the options that are left.
fn mandatory_mount_drop_unapplicable_options(
    flags: &mut MountPointFlags,
    where_: &str,
    options: Option<&str>,
) -> Result<Option<String>> {
    let unapplicable =
        MountPointFlags::NOAUTO | MountPointFlags::NOFAIL | MountPointFlags::AUTOMOUNT;
    if !flags.intersects(unapplicable) {
        return Ok(options.map(str::to_owned));
    }
    log_debug!(
        "Mount '{where_}' is mandatory, ignoring 'noauto', 'nofail', and 'x-systemd.automount' options."
    );
    flags.remove(unapplicable);
    let names = ["noauto", "nofail", "x-systemd.automount"];
    fstab_filter_options(options, &names).map(|found| Some(found.filtered))
}

fn fstab_options_to_flags(options: Option<&str>, is_swap: bool) -> MountPointFlags {
    let mut flags = MountPointFlags::empty();
    let quota = [
        "usrquota",
        "grpquota",
        "quota",
        "usrjquota",
        "grpjquota",
        "prjquota",
    ];
    for (names, flag) in [
        (&["x-systemd.makefs"][..], MountPointFlags::MAKEFS),
        (&["x-systemd.growfs"], MountPointFlags::GROWFS),
        (&["x-systemd.pcrfs"], MountPointFlags::PCRFS),
        (&["x-systemd.validatefs"], MountPointFlags::VALIDATEFS),
        (&quota, MountPointFlags::QUOTA),
    ] {
        flags.set(flag, fstab_test_option(options, names));
    }
    flags.set(
        MountPointFlags::NOAUTO,
        fstab_test_yes_no_option(options, "noauto", "auto"),
    );
    flags.set(
        MountPointFlags::NOFAIL,
        fstab_test_yes_no_option(options, "nofail", "fail"),
    );
    if !is_swap {
        flags.set(
            MountPointFlags::RW_ONLY,
            fstab_test_option(options, &["x-systemd.rw-only"]),
        );
        flags.set(
            MountPointFlags::AUTOMOUNT,
            fstab_test_option(
                options,
                &["comment=systemd.automount", "x-systemd.automount"],
            ),
        );
    }
    flags
}

/// Returns the path, and whether it is another one now. `type_` is for the messages.
fn canonicalize_mount_path(path: &str, type_: &str, prefix_sysroot: bool) -> (String, bool) {
    let flags = ChaseFlags::PREFIX_ROOT | ChaseFlags::NONEXISTENT | ChaseFlags::NO_SYNC;
    let p = match chase(path, prefix_sysroot.then_some("/sysroot"), flags) {
        Ok(chased) => chased.path,
        Err(e) => {
            log_debug_errno!(e, "Failed to chase '{path}', using as-is");
            if prefix_sysroot {
                path_simplify(&path_join(&["/sysroot", path]))
            } else {
                path_simplify(path)
            }
        }
    };
    let changed = path != p;
    if changed {
        log_debug!("Canonicalized {type_}={path} to {p}");
    }
    (p, changed)
}

fn sysroot_fstab_path() -> String {
    std::env::var("SYSTEMD_SYSROOT_FSTAB").unwrap_or("/sysroot/etc/fstab".into())
}

/// From dracut.cmdline(7):
///
/// - `root=[<server-ip>:]<root-dir>[:<nfs-options>]`
/// - `root=nfs:[<server-ip>:]<root-dir>[:<nfs-options>]`, `root=nfs4:...`
/// - `root={dhcp|dhcp6}`
///
/// Without a server the one that DHCP names is used. IPv6 addresses are in brackets.
fn mount_source_is_nfsroot(what: &str) -> Result<bool> {
    if path_equal(what, "/dev/nfs")
        || matches!(what, "dhcp" | "dhcp6")
        || what.starts_with("nfs:")
        || what.starts_with("nfs4:")
    {
        return Ok(true);
    }
    if let Some(address) = what.strip_prefix('[') {
        let (address, _) = address.split_once(']').ok_or(Errno::EINVAL)?;
        return in_addr_from_string(libc::AF_INET6, address).map(|_| true);
    }
    if let Some((address, _)) = what.split_once(':')
        && in_addr_from_string(libc::AF_INET, address).is_ok()
    {
        return Ok(true);
    }
    Ok(path_is_absolute(what) && path_startswith(what, "/dev").is_none())
}

/// Returns the source if it is for us to handle.
fn validate_root_or_usr_mount_source<'a>(
    what: Option<&'a str>,
    switch_name: &str,
) -> Option<&'a str> {
    let Some(what) = what.filter(|w| !w.is_empty()) else {
        log_debug!("No {switch_name} switch specified on the kernel command line.");
        return None;
    };
    if what == "off" {
        log_debug!("Skipping {switch_name} directory handling, as this was explicitly turned off.");
        return None;
    }
    if parse_gpt_auto_root(switch_name, what) != GptAutoRoot::Off {
        log_debug!("Skipping {switch_name} directory handling, as gpt-auto was requested.");
        return None;
    }
    if what == "fstab" {
        log_debug!("Using initrd's fstab for {switch_name} configuration.");
        return None;
    }
    match mount_source_is_nfsroot(what) {
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to determine if the {switch_name} directory is on NFS, assuming not"
            );
        }
        Ok(true) => {
            log_debug!("Skipping {switch_name} directory handling, as root on NFS was requested.");
            return None;
        }
        Ok(false) => {}
    }
    for (prefix, kind) in [
        ("cifs://", "CIFS"),
        ("iscsi:", "iSCSI"),
        ("live:", "live image"),
    ] {
        if what.starts_with(prefix) {
            log_debug!(
                "Skipping {switch_name} directory handling, as root on {kind} was requested."
            );
            return None;
        }
    }
    Some(what)
}

/// The path after `bind:`, `Err` if it is no good.
fn parse_bind_source<'a>(
    what: &'a str,
    switch_name: &str,
) -> std::result::Result<Option<&'a str>, ()> {
    let Some(bind) = what.strip_prefix("bind:") else {
        return Ok(None);
    };
    if path_is_valid(bind) && path_is_absolute(bind) {
        return Ok(Some(bind));
    }
    log_debug!("Invalid {switch_name}bind: source path, ignoring: {bind}");
    Err(())
}

fn do_daemon_reload() -> Result {
    log_debug!("Calling org.freedesktop.systemd1.Manager.Reload()...");
    let bus = bus_connect_system_systemd()
        .map_err(|e| log_error_errno!(e, "Failed to get D-Bus connection"))?;
    bus_service_manager_reload(&bus)?;

    // The new units are among the dependencies of the targets, but were not when those were started.
    let mut r = Ok(());
    for unit in [SPECIAL_INITRD_FS_TARGET, SPECIAL_SWAP_TARGET] {
        log_info!("Requesting {unit}/start/replace...");
        let started = bus_call_method(&bus, &BUS_SYSTEMD_MGR, "StartUnit", &(unit, "replace"));
        r = r.and(started.map(drop).map_err(|e| {
            log_full_errno_field!(
                LOG_ERR,
                e.errno(),
                "Failed to (re)start {unit}: {}",
                e.bus_error_message()
            )
        }));
    }
    bus.flush_close();
    r
}

/// What [`Generator::add_mount`] makes a unit of.
struct MountUnit<'a> {
    source: &'a str,
    what: &'a str,
    where_: &'a str,
    /// If following symlinks led from there to `where_`.
    original_where: Option<&'a str>,
    fstype: Option<&'a str>,
    opts: Option<&'a str>,
    passno: i32,
    flags: MountPointFlags,
    target_unit: &'a str,
    extra_after: Option<&'a str>,
}

#[derive(Default)]
struct Args {
    fstab_disabled: bool,
    swap_disabled: bool,
    verity_disabled: bool,
    root_what: Option<String>,
    root_fstype: Option<String>,
    root_options: Option<String>,
    root_hash: Option<String>,
    root_rw: Option<bool>,
    usr_what: Option<String>,
    usr_fstype: Option<String>,
    usr_options: Option<String>,
    usr_hash: Option<String>,
    volatile_mode: Option<VolatileMode>,
    mounts: Vec<Mount>,
}

fn extend_options(options: &mut Option<String>, s: &str) {
    strextend_with_separator(options.get_or_insert_default(), ",", s);
}

impl Args {
    /// Of `root=`, `rootfstype=` and the like the last one counts, while `rootflags=` add up.
    fn parse_proc_cmdline_item(&mut self, key: &str, value: Option<&str>) {
        let non_empty = || empty_to_null(value).map(str::to_owned);
        match key {
            "fstab" | "rd.fstab" => match value.map_or(Ok(true), parse_boolean) {
                Ok(b) => self.fstab_disabled = !fstab_set_enabled(b),
                Err(_) => log_warning!(
                    "Failed to parse fstab switch {}. Ignoring.",
                    value.unwrap_or_default()
                ),
            },
            "root" if !proc_cmdline_value_missing(key, value) => self.root_what = non_empty(),
            "rootfstype" if !proc_cmdline_value_missing(key, value) => {
                self.root_fstype = non_empty();
            }
            "rootflags" if !proc_cmdline_value_missing(key, value) => {
                extend_options(&mut self.root_options, value.unwrap_or_default());
            }
            "roothash" if !proc_cmdline_value_missing(key, value) => self.root_hash = non_empty(),
            "mount.usr" if !proc_cmdline_value_missing(key, value) => self.usr_what = non_empty(),
            "mount.usrfstype" if !proc_cmdline_value_missing(key, value) => {
                self.usr_fstype = non_empty();
            }
            "mount.usrflags" if !proc_cmdline_value_missing(key, value) => {
                extend_options(&mut self.usr_options, value.unwrap_or_default());
            }
            "usrhash" if !proc_cmdline_value_missing(key, value) => self.usr_hash = non_empty(),
            "rw" if value.is_none() => self.root_rw = Some(true),
            "ro" if value.is_none() => self.root_rw = Some(false),
            "systemd.volatile" => match value {
                None => self.volatile_mode = Some(VolatileMode::Yes),
                Some(value) => match VolatileMode::parse(value) {
                    Some(mode) => self.volatile_mode = Some(mode),
                    None => {
                        log_full_errno_field!(
                            LOG_WARNING,
                            Errno::EINVAL,
                            "Failed to parse systemd.volatile= argument: {value}"
                        );
                    }
                },
            },
            "systemd.swap" => match value.map_or(Ok(true), parse_boolean) {
                Ok(b) => self.swap_disabled = !b,
                Err(_) => log_warning!(
                    "Failed to parse systemd.swap switch {}. Ignoring.",
                    value.unwrap_or_default()
                ),
            },
            "systemd.verity" => match value.map_or(Ok(true), parse_boolean) {
                Ok(b) => self.verity_disabled = !b,
                Err(_) => log_warning!(
                    "Failed to parse systemd.verity= kernel command line switch {}. Ignoring.",
                    value.unwrap_or_default()
                ),
            },
            "systemd.mount-extra" | "rd.systemd.mount-extra"
                if !proc_cmdline_value_missing(key, value) =>
            {
                let value = value.unwrap_or_default();
                match Mount::parse(key.starts_with("rd."), value) {
                    Ok(m) => self.mounts.push(m),
                    Err(_) => log_warning!(
                        "Failed to parse systemd.mount-extra= option, ignoring: {value}"
                    ),
                }
            }
            "systemd.swap-extra" | "rd.systemd.swap-extra"
                if !proc_cmdline_value_missing(key, value) =>
            {
                let value = value.unwrap_or_default();
                match Mount::parse_swap(key.starts_with("rd."), value) {
                    Ok(m) => self.mounts.push(m),
                    Err(_) => log_warning!(
                        "Failed to parse systemd.swap-extra= option, ignoring: {value}"
                    ),
                }
            }
            _ => {}
        }
    }

    /// The device if there is a hash and no other device: that of Verity.
    fn determine_device(&self, hash: Option<&str>, name: &str) -> Option<String> {
        if hash.is_none() || self.verity_disabled {
            return None;
        }
        let what = path_join(&["/dev/mapper/", name]);
        log_info!("Using verity {name} device {what}.");
        Some(what)
    }

    /// Verity is always read-only.
    fn determine_root(&mut self) {
        if self.root_what.is_none()
            && let Some(what) = self.determine_device(self.root_hash.as_deref(), "root")
        {
            self.root_what = Some(what);
            self.root_rw = Some(false);
        }
    }

    fn determine_usr(&mut self) {
        if self.usr_what.is_none()
            && let Some(what) = self.determine_device(self.usr_hash.as_deref(), "usr")
        {
            self.usr_what = Some(what);
            extend_options(&mut self.usr_options, "ro");
        }
    }
}

struct Generator {
    args: Args,
    dest: String,
    dest_late: String,
    /// Only look whether there is something in the host's fstab for the initrd.
    sysroot_check: bool,
    sysfs_check: OnceCell<bool>,
}

impl Generator {
    /// Returns whether there is a unit now, or would be in the check mode. So do the others.
    fn add_swap(
        &self,
        source: &str,
        what: &str,
        options: Option<&str>,
        flags: MountPointFlags,
    ) -> Result<bool> {
        if access("/proc/swaps", AccessFlags::F_OK).is_err() {
            log_info!("Swap not supported, ignoring swap entry for {what}.");
            return Ok(false);
        }
        if detect_container().is_ok_and(|v| v != Virtualization::None) {
            log_info!("Running in a container, ignoring swap entry for {what}.");
            return Ok(false);
        }
        if self.sysroot_check {
            log_info!("{what} should be enabled in the initrd, will request daemon-reload.");
            return Ok(true);
        }

        let is_network = fstab_test_option(options, &["_netdev"]);
        log_debug!(
            "Found swap entry what={what} makefs={} growfs={} pcrfs={} validatefs={} noauto={} nofail={} netdev={}",
            yes_no(flags.contains(MountPointFlags::MAKEFS)),
            yes_no(flags.contains(MountPointFlags::GROWFS)),
            yes_no(flags.contains(MountPointFlags::PCRFS)),
            yes_no(flags.contains(MountPointFlags::VALIDATEFS)),
            yes_no(flags.contains(MountPointFlags::NOAUTO)),
            yes_no(flags.contains(MountPointFlags::NOFAIL)),
            yes_no(is_network)
        );

        let name = unit_name_from_path(what, ".swap")
            .map_err(|e| log_error_errno!(e, "Failed to generate unit name"))?;
        let mut f = generator_open_unit_file(&self.dest, Some(source), &name)?;
        unit_write!(
            &mut f,
            "[Unit]\n\
             Documentation=man:fstab(5) man:systemd-fstab-generator(8)\n\
             SourcePath={source}\n"
        );
        generator_write_blockdev_dependency(&mut f, what)?;
        unit_write!(&mut f, "\n[Swap]\n");
        write_what(&mut f, what);
        write_options(&mut f, options);
        flush(&mut f, &name)?;

        generator_write_device_timeout(&self.dest, what, options)?;
        if is_network {
            generator_write_network_device_deps(&self.dest, what, None, options)?;
        }
        if flags.contains(MountPointFlags::MAKEFS) {
            generator_hook_up_mkswap(&self.dest, what)?;
        }
        for (flag, doing) in [
            (MountPointFlags::GROWFS, "growing"),
            (MountPointFlags::PCRFS, "measuring"),
            (MountPointFlags::VALIDATEFS, "validating"),
        ] {
            if flags.contains(flag) {
                log_warning!("{what}: {doing} swap devices is currently unsupported.");
            }
        }
        if !flags.contains(MountPointFlags::NOAUTO) {
            let target = if is_network {
                SPECIAL_REMOTE_FS_TARGET
            } else {
                SPECIAL_SWAP_TARGET
            };
            let dep_type = if flags.contains(MountPointFlags::NOFAIL) {
                "wants"
            } else {
                "requires"
            };
            generator_add_symlink(&self.dest, target, dep_type, &name)?;
        }
        Ok(true)
    }

    fn add_mount(&self, dest: &str, m: &MountUnit) -> Result<bool> {
        if m.fstype == Some("autofs") {
            return Ok(false);
        }
        if !is_path(m.where_) {
            log_warning!("Mount point {} is not a valid path, ignoring.", m.where_);
            return Ok(false);
        }
        if mount_point_is_api(m.where_) || mount_point_ignore(m.where_) {
            return Ok(false);
        }
        if self.sysroot_check {
            log_info!(
                "{} should be mounted in the initrd, will request daemon-reload.",
                m.where_
            );
            return Ok(true);
        }

        let mut flags = m.flags;
        let mut opts = m.opts.map(str::to_owned);
        let mut wanted_by = fstab_filter_options_values(m.opts, &["x-systemd.wanted-by"])?.values;
        let mut required_by =
            fstab_filter_options_values(m.opts, &["x-systemd.required-by"])?.values;
        if path_in_set(m.where_, &["/", "/usr"]) {
            opts = mandatory_mount_drop_unapplicable_options(&mut flags, m.where_, m.opts)?;
            if !wanted_by.is_empty() {
                log_debug!("Ignoring 'x-systemd.wanted-by=' option for root/usr device.");
            }
            if !required_by.is_empty() {
                log_debug!("Ignoring 'x-systemd.required-by=' option for root/usr device.");
            }
            required_by.clear();
            wanted_by.clear();
        }

        let name = unit_name_from_path(m.where_, ".mount")
            .map_err(|e| log_error_errno!(e, "Failed to generate unit name"))?;
        let mut f = generator_open_unit_file(dest, Some(m.source), &name)?;
        unit_write!(
            &mut f,
            "[Unit]\n\
             Documentation=man:fstab(5) man:systemd-fstab-generator(8)\n\
             SourcePath={}\n",
            m.source
        );

        if matches!(m.fstype, Some("nfs" | "nfs4"))
            && !flags.contains(MountPointFlags::AUTOMOUNT)
            && fstab_test_yes_no_option(opts.as_deref(), "bg", "fg")
        {
            // The manager does what 'bg' is for, so mount.nfs gets 'fg'. The default of 'retry' of the
            // former, 10000 minutes instead of 2, has to stay, and our timeout must not interfere. Being
            // first, what fstab says overrides these.
            opts = Some(format!(
                "x-systemd.mount-timeout=infinity,retry=10000,nofail,{},fg",
                opts.unwrap_or_default()
            ));
            flags.insert(MountPointFlags::NOFAIL);
        }
        let opts = opts.as_deref();

        // Who says who wants the mount does not get the usual target.
        let target_unit = (wanted_by.is_empty() && required_by.is_empty()).then_some(m.target_unit);
        if target_unit.is_none() {
            unit_write!(
                &mut f,
                "DefaultDependencies=no\n\
                 Conflicts=umount.target\n\
                 Before=umount.target\n"
            );
        }
        write_extra_dependencies(&mut f, m.where_, opts)?;
        // Explicit, in case the target has DefaultDependencies=no.
        if let Some(target) = target_unit
            && !flags.contains(MountPointFlags::NOFAIL)
        {
            unit_write!(&mut f, "Before={target}\n");
        }
        if let Some(after) = m.extra_after {
            unit_write!(&mut f, "After={after}\n");
        }
        if m.passno != 0 {
            generator_write_fsck_deps(&mut f, dest, m.what, m.where_, m.fstype, opts)?;
        }
        generator_write_blockdev_dependency(&mut f, m.what)?;

        unit_write!(&mut f, "\n[Mount]\n");
        write_what(&mut f, m.what);
        if let Some(original) = m.original_where {
            unit_write!(&mut f, "# Canonicalized from {original}\n");
        }
        let where_escaped = specifier_escape(m.where_);
        unit_write!(&mut f, "Where={where_escaped}\n");
        if let Some(t) = m.fstype.filter(|t| !t.is_empty() && *t != "auto") {
            unit_write!(&mut f, "Type={}\n", specifier_escape(t));
        }
        let (_, filtered) = generator_write_device_timeout(dest, m.what, opts)?;
        generator_write_network_device_deps(dest, m.what, Some(m.where_), opts)?;
        if in_initrd() && path_equal(m.where_, "/sysroot") && is_device_path(m.what) {
            generator_write_initrd_root_device_deps(dest, m.what)?;
        }
        generator_write_mount_timeout(&mut f, m.where_, opts)?;
        write_options(&mut f, filtered.as_deref());
        if flags.contains(MountPointFlags::RW_ONLY) {
            unit_write!(&mut f, "ReadWriteOnly=yes\n");
        }
        flush(&mut f, &name)?;

        hook_up_services(dest, m, flags, target_unit)?;

        let automount_name = if flags.contains(MountPointFlags::AUTOMOUNT) {
            Some(add_automount(dest, m, &where_escaped, opts)?)
        } else {
            None
        };
        let unit_name = automount_name.as_deref().unwrap_or(&name);
        if let Some(target) = target_unit {
            // With an automount unit it is that one that is started, which 'noauto' is not about.
            if !flags.contains(MountPointFlags::NOAUTO) || automount_name.is_some() {
                let dep_type = if flags.contains(MountPointFlags::NOFAIL) {
                    "wants"
                } else {
                    "requires"
                };
                generator_add_symlink(dest, target, dep_type, unit_name)?;
            }
            return Ok(true);
        }
        for s in &wanted_by {
            generator_add_symlink(dest, s, "wants", unit_name)?;
        }
        for s in &required_by {
            generator_add_symlink(dest, s, "requires", unit_name)?;
        }
        if flags.intersects(MountPointFlags::NOAUTO | MountPointFlags::NOFAIL) {
            log_warning!(
                "x-systemd.wanted-by= and/or x-systemd.required-by= specified, 'noauto' and 'nofail' have no effect."
            );
        }
        Ok(true)
    }

    fn sysfs_check(&self) -> bool {
        *self
            .sysfs_check
            .get_or_init(|| match secure_getenv_bool("SYSTEMD_SYSFS_CHECK") {
                Ok(b) => b,
                Err(e) => {
                    if e != Errno::ENXIO {
                        log_debug_errno!(e, "Failed to parse $SYSTEMD_SYSFS_CHECK, ignoring");
                    }
                    true
                }
            })
    }

    fn add_sysusr_sysroot_usr_bind_mount(&self, source: &str, validatefs: bool) -> Result<bool> {
        log_debug!(
            "Synthesizing entry what=/sysusr/usr where=/sysroot/usr opts=bind validatefs={}",
            yes_no(validatefs)
        );
        let mut flags = MountPointFlags::empty();
        flags.set(MountPointFlags::VALIDATEFS, validatefs);
        self.add_mount(
            &self.dest,
            &MountUnit {
                source,
                what: "/sysusr/usr",
                where_: "/sysroot/usr",
                original_where: None,
                fstype: None,
                opts: Some("bind"),
                passno: 0,
                flags,
                target_unit: SPECIAL_INITRD_FS_TARGET,
                extra_after: None,
            },
        )
    }

    /// `accept_root` only matters with `prefix_sysroot`.
    fn parse_fstab_one(
        &self,
        entry: &Entry,
        prefix_sysroot: bool,
        accept_root: bool,
        use_swap_enabled: bool,
    ) -> Result<bool> {
        let source = entry.source;
        let mut options = entry.options;
        if prefix_sysroot && !mount_in_initrd(entry.where_, options, accept_root) {
            return Ok(false);
        }

        let is_swap = entry.fstype == "swap";
        if is_swap && use_swap_enabled && self.args.swap_disabled {
            log_info!(
                "Swap unit generation disabled on kernel command line, ignoring swap entry for {}.",
                entry.what
            );
            return Ok(false);
        }

        let mut what = fstab_node_to_udev_node(entry.what);
        if path_is_read_only_fs("/sys").unwrap_or(false)
            && (what == "sysfs" || self.sysfs_check() && is_device_path(&what))
        {
            log_info!("/sys/ is read-only (running in a container?), ignoring mount for {what}.");
            return Ok(false);
        }

        let mut flags = fstab_options_to_flags(options, is_swap);
        if is_swap {
            return self.add_swap(source, &what, options, flags);
        }

        let passno = if entry.passno < 0 {
            i32::from(is_device_path(&what))
        } else {
            entry.passno
        };
        let where_original = entry.where_.unwrap_or_default();
        if !is_path(where_original) {
            log_warning!("Mount point {where_original} is not a valid path, ignoring.");
            return Ok(false);
        }

        // Symlinks in fstab have always worked, but not in mount units. They may lead to the mount point of
        // another entry, which does not have to exist yet.
        let (where_, where_changed) =
            canonicalize_mount_path(where_original, "where", prefix_sysroot);
        if prefix_sysroot && fstab_is_bind(options, Some(entry.fstype)) {
            (what, _) = canonicalize_mount_path(&what, "what", prefix_sysroot);
        }

        log_debug!(
            "Found entry what={what} where={where_} type={} makefs={} growfs={} pcrfs={} validatefs={} noauto={} nofail={}",
            entry.fstype,
            yes_no(flags.contains(MountPointFlags::MAKEFS)),
            yes_no(flags.contains(MountPointFlags::GROWFS)),
            yes_no(flags.contains(MountPointFlags::PCRFS)),
            yes_no(flags.contains(MountPointFlags::VALIDATEFS)),
            yes_no(flags.contains(MountPointFlags::NOAUTO)),
            yes_no(flags.contains(MountPointFlags::NOFAIL))
        );

        let is_sysroot = in_initrd() && path_equal(&where_, "/sysroot");
        // See add_sysroot_usr_mount() for why this goes to /sysusr/usr/ first.
        let is_sysroot_usr = in_initrd() && path_equal(&where_, "/sysroot/usr");
        let target_unit = if is_sysroot {
            SPECIAL_INITRD_ROOT_FS_TARGET
        } else if is_sysroot_usr {
            SPECIAL_INITRD_USR_FS_TARGET
        } else if prefix_sysroot {
            SPECIAL_INITRD_FS_TARGET
        } else if mount_is_network(entry.fstype, options) {
            SPECIAL_REMOTE_FS_TARGET
        } else {
            SPECIAL_LOCAL_FS_TARGET
        };

        let mandatory_options;
        if is_sysroot || is_sysroot_usr {
            mandatory_options =
                mandatory_mount_drop_unapplicable_options(&mut flags, &where_, options)?;
            options = mandatory_options.as_deref();
        }
        let mut unit = MountUnit {
            source,
            what: &what,
            where_: &where_,
            original_where: where_changed.then_some(where_original),
            fstype: Some(entry.fstype),
            opts: options,
            passno,
            flags,
            target_unit,
            extra_after: None,
        };
        if is_sysroot_usr {
            unit.where_ = "/sysusr/usr";
            unit.original_where = None;
            unit.flags.remove(MountPointFlags::VALIDATEFS);
        }
        if !self.add_mount(&self.dest, &unit)? {
            return Ok(false);
        }
        if is_sysroot_usr {
            let validatefs = flags.contains(MountPointFlags::VALIDATEFS);
            self.add_sysusr_sysroot_usr_bind_mount(source, validatefs)?;
        }
        Ok(true)
    }

    fn parse_fstab(&self, prefix_sysroot: bool) -> Result<bool> {
        let fstab = if prefix_sysroot {
            sysroot_fstab_path()
        } else {
            fstab_path()
        };
        log_debug!("Parsing {fstab}...");
        let data = match std::fs::read(&fstab).map_err(|e| errno_of(&e)) {
            Ok(data) => data,
            Err(Errno::ENOENT) => return Ok(false),
            Err(e) => {
                // libmount only notices when it reads.
                let e = if e == Errno::EISDIR { Errno::EINVAL } else { e };
                return Err(log_error_errno!(e, "Failed to parse '{fstab}'"));
            }
        };

        let mut ret = Ok(false);
        for fs in &parse_fstab_data(&data) {
            let r = self.parse_fstab_one(&Entry::new(&fstab, fs), prefix_sysroot, false, true);
            if self.sysroot_check && r == Ok(true) {
                return Ok(true);
            }
            ret = ret.and(r.map(|_| false));
        }
        ret
    }

    fn add_sysroot_mount(&self) -> Result {
        let args = &self.args;
        let root = validate_root_or_usr_mount_source(args.root_what.as_deref(), "root=");
        let Some(root) = root else { return Ok(()) };
        let Ok(bind) = parse_bind_source(root, "root=") else {
            return Ok(());
        };

        let mut fstype = args.root_fstype.as_deref();
        let mut extra_opts = None;
        let mut default_rw = true;
        let what = if let Some(bind) = bind {
            fstype = None;
            extra_opts = Some("bind");
            bind.to_owned()
        } else if root == "tmpfs" {
            fstype = fstype.or(Some("tmpfs"));
            // Else everybody could write to it.
            if fstype == Some("tmpfs")
                && !fstab_test_option(args.root_options.as_deref(), &["mode"])
            {
                extra_opts = Some("mode=0755");
            }
            // Just for show, in /proc/self/mountinfo.
            "rootfs".to_owned()
        } else {
            default_rw = false;
            fstab_node_to_udev_node(root)
        };

        let mut options = args.root_options.clone();
        if args.root_rw.is_some() || !fstab_test_option(options.as_deref(), &["ro", "rw"]) {
            let rw = args.root_rw.unwrap_or(default_rw);
            extend_options(&mut options, if rw { "rw" } else { "ro" });
        }
        if let Some(extra) = extra_opts {
            extend_options(&mut options, extra);
        }
        // A bind mount inherits the flags of the file system that the source is on. That is often /run/, with
        // nosuid and nodev, which would break the root file system of an OS.
        if bind.is_some() {
            for (add, test) in [
                ("suid", ["suid", "nosuid"]),
                ("dev", ["dev", "nodev"]),
                ("exec", ["exec", "noexec"]),
            ] {
                if !fstab_test_option(options.as_deref(), &test) {
                    extend_options(&mut options, add);
                }
            }
        }
        log_debug!(
            "Found entry what={what} where=/sysroot type={} opts={}",
            strna(fstype),
            options.as_deref().unwrap_or_default()
        );

        let flags = fstab_options_to_flags(options.as_deref(), false)
            & (MountPointFlags::MAKEFS | MountPointFlags::VALIDATEFS);
        self.add_mount(
            &self.dest,
            &MountUnit {
                source: PROC_CMDLINE,
                what: &what,
                where_: "/sysroot",
                original_where: None,
                fstype,
                opts: options.as_deref(),
                passno: i32::from(is_device_path(&what)),
                flags,
                target_unit: SPECIAL_INITRD_ROOT_FS_TARGET,
                extra_after: Some("imports.target"),
            },
        )
        .map(drop)
    }

    /// Returns whether there is a unit for /usr/.
    ///
    /// The file system is mounted to /sysusr/usr/ first, and bound to /sysroot/usr/ from there. There are systems that
    /// only have /usr/ in the beginning, and systemd-repart creates the root file system as the configuration in
    /// /usr/ says. Such software comes after initrd-usr-fs.target, before initrd-fs.target, and looks for its
    /// configuration in both places.
    fn add_sysroot_usr_mount(&mut self) -> Result<bool> {
        let args = &mut self.args;
        if args.usr_what.is_none() && args.usr_fstype.is_none() && args.usr_options.is_none() {
            return Ok(false);
        }
        // /usr/ may only have another mount option, such as another subvolume.
        args.usr_what = args.usr_what.take().or(args.root_what.clone());
        args.usr_fstype = args.usr_fstype.take().or(args.root_fstype.clone());
        args.usr_options = args.usr_options.take().or(args.root_options.clone());

        let args = &self.args;
        let usr = validate_root_or_usr_mount_source(args.usr_what.as_deref(), "mount.usr=");
        let Some(usr) = usr else { return Ok(false) };
        let Ok(bind) = parse_bind_source(usr, "mount.usr=") else {
            return Ok(false);
        };
        let what = bind.map_or_else(|| fstab_node_to_udev_node(usr), str::to_owned);
        let fstype = args.usr_fstype.as_deref();

        let mut options = args.usr_options.clone();
        if !fstab_test_option(options.as_deref(), &["ro", "rw"]) {
            let rw = args.root_rw == Some(true);
            extend_options(&mut options, if rw { "rw" } else { "ro" });
        }
        if bind.is_some() {
            extend_options(&mut options, "bind");
        }
        let options = options.as_deref();
        log_debug!(
            "Found entry what={what} where=/sysusr/usr type={} opts={}",
            strna(fstype),
            options.unwrap_or_default()
        );

        let flags = fstab_options_to_flags(options, false);
        self.add_mount(
            &self.dest,
            &MountUnit {
                source: PROC_CMDLINE,
                what: &what,
                where_: "/sysusr/usr",
                original_where: None,
                fstype,
                opts: options,
                passno: i32::from(is_device_path(&what)),
                flags: flags & MountPointFlags::MAKEFS,
                target_unit: SPECIAL_INITRD_USR_FS_TARGET,
                extra_after: Some("imports.target"),
            },
        )?;
        let validatefs = flags.contains(MountPointFlags::VALIDATEFS);
        self.add_sysusr_sysroot_usr_bind_mount(PROC_CMDLINE, validatefs)?;
        Ok(true)
    }

    fn add_sysroot_usr_mount_or_fallback(&mut self) -> Result {
        if self.add_sysroot_usr_mount()? {
            return Ok(());
        }
        // /usr/ is on the root file system then, and initrd-usr-fs.target still has to mean that it is there.
        generator_add_symlink(
            &self.dest,
            SPECIAL_INITRD_USR_FS_TARGET,
            "requires",
            "sysroot.mount",
        )
    }

    /// The service replaces the root file system by a tmpfs, or puts one on top, and leaves /usr/.
    fn add_volatile_root(&self) -> Result {
        if !matches!(
            self.args.volatile_mode,
            Some(VolatileMode::Yes | VolatileMode::Overlay)
        ) {
            return Ok(());
        }
        generator_add_symlink(
            &self.dest,
            SPECIAL_INITRD_ROOT_FS_TARGET,
            "requires",
            &format!("{SYSTEM_DATA_UNIT_DIR}/{SPECIAL_VOLATILE_ROOT_SERVICE}"),
        )
    }

    /// In the late directory, so that everything else takes precedence.
    fn add_volatile_var(&self) -> Result {
        if self.args.volatile_mode != Some(VolatileMode::State) {
            return Ok(());
        }
        self.add_mount(
            &self.dest_late,
            &MountUnit {
                source: PROC_CMDLINE,
                what: "tmpfs",
                where_: "/var",
                original_where: None,
                fstype: Some("tmpfs"),
                opts: Some(&format!("mode=0755{TMPFS_LIMITS_VAR}")),
                passno: 0,
                flags: MountPointFlags::empty(),
                target_unit: SPECIAL_LOCAL_FS_TARGET,
                extra_after: None,
            },
        )
        .map(drop)
    }

    fn add_mounts_from_cmdline(&self) -> Result {
        let mut ret = Ok(());
        for m in &self.args.mounts {
            if m.for_initrd && !in_initrd() {
                continue;
            }
            let entry = Entry {
                source: PROC_CMDLINE,
                what: &m.what,
                where_: m.where_.as_deref(),
                fstype: &m.fstype,
                options: m.options.as_deref(),
                passno: -1,
            };
            let r = self.parse_fstab_one(&entry, !m.for_initrd && in_initrd(), true, false);
            ret = ret.and(r.map(drop));
        }
        ret
    }

    fn add_mounts_from_creds(&self, prefix_sysroot: bool) -> Result {
        let cred = if in_initrd() && !prefix_sysroot {
            "fstab.extra.initrd"
        } else {
            "fstab.extra"
        };
        let Some(b) = read_credential_with_decryption(cred)? else {
            return Ok(());
        };
        let mut ret = Ok(());
        for fs in &parse_fstab_data(&b) {
            let entry = Entry::new("/run/credentials", fs);
            let r = self.parse_fstab_one(&entry, prefix_sysroot, true, true);
            ret = ret.and(r.map(drop));
        }
        ret
    }

    /// The check has the manager reload if there is something, which starts us again as a generator, this time with
    /// /sysroot/etc/fstab in place.
    fn run(&mut self) -> Result {
        let args = &mut self.args;
        let parsed = proc_cmdline_parse(
            |key: &str, value: Option<&str>| {
                args.parse_proc_cmdline_item(key, value);
                Ok(())
            },
            ProcCmdlineFlags::empty(),
        );
        if let Err(e) = parsed {
            log_warning_errno!(e, "Failed to parse kernel command line, ignoring");
        }
        args.determine_root();
        args.determine_usr();

        if self.sysroot_check {
            if self.parse_fstab(true)? {
                return do_daemon_reload();
            }
            log_debug!("Nothing interesting found, not doing daemon-reload.");
            return Ok(());
        }

        // Whatever goes wrong with one file system is no reason to leave out the others.
        let mut r = Ok(());
        if in_initrd() {
            r = r.and(self.add_sysroot_mount());
            r = r.and(self.add_sysroot_usr_mount_or_fallback());
            r = r.and(self.add_volatile_root());
        } else {
            r = r.and(self.add_volatile_var());
        }
        if !self.args.fstab_disabled {
            r = r.and(self.parse_fstab(false).map(drop));
            if in_initrd() {
                r = r.and(self.parse_fstab(true).map(drop));
            } else {
                r = r.and(generator_enable_remount_fs_service(&self.dest));
            }
        }
        r = r.and(self.add_mounts_from_cmdline());
        r = r.and(self.add_mounts_from_creds(false));
        if in_initrd() {
            r = r.and(self.add_mounts_from_creds(true));
        }
        r
    }
}

fn flush(f: &mut UnitFile, name: &str) -> Result {
    f.flush()
        .map_err(|e| log_error_errno!(errno_of(&e), "Failed to write unit file {name}"))
}

/// The services that format, grow, measure and check the file system.
fn hook_up_services(
    dest: &str,
    m: &MountUnit,
    flags: MountPointFlags,
    target_unit: Option<&str>,
) -> Result {
    if flags.contains(MountPointFlags::MAKEFS) {
        generator_hook_up_mkfs(dest, m.what, m.where_, m.fstype)?;
    }
    if flags.contains(MountPointFlags::GROWFS) {
        generator_hook_up_growfs(dest, m.where_, target_unit)?;
    }
    if flags.contains(MountPointFlags::PCRFS) {
        match efi_measured_os(LOG_WARNING) {
            Ok(false) => log_debug!(
                "OS measurements not explicitly requested and kernel stub did not measure kernel image into PCR, skipping userspace measurement, too."
            ),
            Ok(true) => generator_hook_up_pcrfs(dest, m.where_, target_unit)?,
            // It was logged.
            Err(_) => {}
        }
    }
    if flags.contains(MountPointFlags::VALIDATEFS) {
        generator_hook_up_validatefs(dest, m.where_, target_unit)?;
    }
    if flags.contains(MountPointFlags::QUOTA) {
        match generator_hook_up_quotacheck(dest, m.what, m.where_, target_unit, m.fstype) {
            Ok(true) => generator_hook_up_quotaon(dest, m.where_, target_unit)?,
            Ok(false) | Err(Errno::EOPNOTSUPP) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Returns the name of the unit.
fn add_automount(
    dest: &str,
    m: &MountUnit,
    where_escaped: &str,
    opts: Option<&str>,
) -> Result<String> {
    let name = unit_name_from_path(m.where_, ".automount")
        .map_err(|e| log_error_errno!(e, "Failed to generate unit name"))?;
    let mut f = generator_open_unit_file(dest, Some(m.source), &name)?;
    unit_write!(
        &mut f,
        "[Unit]\n\
         SourcePath={}\n\
         Documentation=man:fstab(5) man:systemd-fstab-generator(8)\n\
         \n\
         [Automount]\n\
         Where={where_escaped}\n",
        m.source
    );
    generator_write_unit_timeout(
        &mut f,
        m.where_,
        opts,
        &["x-systemd.idle-timeout"],
        "TimeoutIdleSec",
    )?;
    flush(&mut f, &name)?;
    Ok(name)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() hands over the arguments"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    let argv0 = argv.first().map(|a| a.to_string_lossy());
    let sysroot_check = invoked_as(&argv0.unwrap_or_default(), "systemd-sysroot-fstab-check");
    let dirs = if sysroot_check {
        log_setup();
        if argv.len() > 1 {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "This program takes no arguments."
            ));
        }
        if !in_initrd() {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "This program is only useful in the initrd."
            ));
        }
        GeneratorDirectories {
            dest: String::new(),
            early: String::new(),
            late: String::new(),
        }
    } else {
        log_setup_generator();
        GeneratorDirectories::from_args(&argv)?
    };
    let mut generator = Generator {
        args: Args::default(),
        dest: dirs.dest,
        dest_late: dirs.late,
        sysroot_check,
        sysfs_check: OnceCell::new(),
    };
    generator.run().map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn generator(dest: &std::path::Path) -> Generator {
        let dest = dest.to_str().unwrap().to_owned();
        Generator {
            args: Args::default(),
            dest_late: dest.clone(),
            dest,
            sysroot_check: false,
            sysfs_check: OnceCell::new(),
        }
    }

    #[test]
    fn mounts_of_the_kernel_command_line() {
        let m = Mount::parse(false, "/dev/sda1:/mnt/a").unwrap();
        assert_eq!((m.what.as_str(), m.fstype.as_str()), ("/dev/sda1", "auto"));
        assert_eq!((m.where_.as_deref(), m.options), (Some("/mnt/a"), None));
        let m = Mount::parse(false, r"a\x3ab:/mnt::ro").unwrap();
        assert_eq!((m.what.as_str(), m.fstype.as_str()), ("a:b", "auto"));
        assert_eq!(m.options.as_deref(), Some("ro"));
        assert!(Mount::parse(false, "x:none:swap").unwrap().where_.is_none());
        for s in ["", "a", "a:b:c:d:e"] {
            assert!(Mount::parse(false, s).is_err(), "{s}");
        }

        let m = Mount::parse_swap(true, "/dev/sda1:pri=1,nofail").unwrap();
        assert_eq!(
            (m.fstype.as_str(), m.options.as_deref()),
            ("swap", Some("pri=1,nofail"))
        );
        assert!(Mount::parse_swap(false, "a:b:c").is_err());
    }

    #[test]
    fn root_on_nfs() {
        for s in [
            "/dev/nfs",
            "dhcp6",
            "nfs:srv:/x",
            "nfs4:/x",
            "[fe80::1]:/x",
            "1.2.3.4:/x",
            "/srv/x",
            "/devices",
        ] {
            assert_eq!(mount_source_is_nfsroot(s), Ok(true), "{s}");
        }
        for s in ["/dev/sda1", "UUID=x", "srv:/x", "tank/root", "/dev"] {
            assert_eq!(mount_source_is_nfsroot(s), Ok(false), "{s}");
        }
        for s in ["[fe80::1", "[nonsense]:/x"] {
            assert_eq!(mount_source_is_nfsroot(s), Err(Errno::EINVAL), "{s}");
        }
    }

    #[test]
    fn options_of_mandatory_mounts() {
        let options = Some("noauto,ro,nofail,x-systemd.automount,x-systemd.growfs");
        let mut flags = fstab_options_to_flags(options, false);
        let left = mandatory_mount_drop_unapplicable_options(&mut flags, "/usr", options);
        assert_eq!(left.unwrap().as_deref(), Some("ro,x-systemd.growfs"));
        assert_eq!(flags, MountPointFlags::GROWFS);
    }

    #[test]
    fn the_last_of_two_options_that_exclude_each_other_counts() {
        let flags = |s| fstab_options_to_flags(Some(s), false);
        assert_eq!(flags("noauto,auto"), MountPointFlags::empty());
        assert_eq!(flags("auto,noauto,fail"), MountPointFlags::NOAUTO);
        assert_eq!(
            flags("nofail,usrquota"),
            MountPointFlags::NOFAIL | MountPointFlags::QUOTA
        );
        let swap = fstab_options_to_flags(Some("x-systemd.automount,nofail"), true);
        assert_eq!(swap, MountPointFlags::NOFAIL);
    }

    /// The early boot depends on this program, so nothing in a fstab may make it panic.
    #[test]
    fn random_entries_do_no_harm() {
        const TOKENS: &[&str] = &[
            "/dev/sda1",
            "UUID=x",
            "LABEL=y",
            "LABEL=\"",
            "UUID=",
            "tmpfs",
            "none",
            "swap",
            "/",
            "/home",
            "/usr",
            "/usr/../..",
            "ext4",
            "nfs",
            "auto",
            "autofs",
            "defaults",
            "noauto,nofail",
            "x-systemd.makefs",
            "bg",
            "ro",
            "0",
            "1",
            "2",
            "-1",
            "#c",
            ":",
            ",",
            "=",
            "-",
            "/dev/",
            "999999999999",
            "x-systemd.automount",
            "x-systemd.after=",
            "x-systemd.requires=a,b",
            "x-systemd.wanted-by=/",
            "x-systemd.device-timeout=x",
            "x-systemd.requires-mounts-for=\"",
            "usrquota",
            "_netdev",
            "bind",
            "\\040",
            "\\",
            "%",
        ];
        let mut state: u64 = 0x0fed_cba9_8765_4321;
        let mut next = |n: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize % n
        };
        let dir = tempfile::tempdir().unwrap();
        let generator = generator(dir.path());
        let mut units = 0;
        for _ in 0..5_000 {
            let mut line = Vec::new();
            for _ in 0..3 + next(4) {
                line.extend_from_slice(TOKENS[next(TOKENS.len())].as_bytes());
                if next(9) == 0 {
                    line.push(next(256) as u8);
                }
                line.push(b' ');
            }
            for fs in &parse_fstab_data(&line) {
                let entry = Entry::new("/etc/fstab", fs);
                let r = generator.parse_fstab_one(&entry, next(2) == 0, true, true);
                units += usize::from(r == Ok(true));
            }
        }
        assert!(units > 20, "{units}");
    }
}
