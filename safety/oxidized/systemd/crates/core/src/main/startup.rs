//! What is done once before the manager is created.

use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use nix::mount::MsFlags;
use nix::unistd::{AccessFlags, access};
use sd_basic::ansi_color::{ANSI_HIGHLIGHT, ANSI_HIGHLIGHT_RED, ANSI_NORMAL};
use sd_basic::architecture::uname_architecture;
use sd_basic::capability_util::{
    cap_test_all, capability_ambient_set_apply, capability_bounding_set_drop,
    capability_bounding_set_drop_usermode, capability_get_ambient,
};
use sd_basic::clock_util::{clock_is_localtime, clock_set_timezone};
use sd_basic::confidential_virt::{ConfidentialVirtualization, detect_confidential_virtualization};
use sd_basic::constants::KERNEL_BASELINE_VERSION;
use sd_basic::copy::{CopyFlags, copy_file_atomic};
use sd_basic::dev_setup::make_inaccessible_nodes;
use sd_basic::env_util::{getenv, set_unset_env};
use sd_basic::escape::{UnescapeFlags, cunescape};
use sd_basic::fileio::{WriteStringFileFlags, read_one_line_file, write_string_file};
use sd_basic::glyph_util::emoji_enabled;
use sd_basic::hostname_setup::hostname_setup;
use sd_basic::initrd_util::in_initrd;
use sd_basic::log::{LOG_DEBUG, LOG_EMERG, LOG_INFO, LOG_WARNING, log_get_show_color};
use sd_basic::loopback_setup::loopback_setup;
use sd_basic::machine_id_setup::{MachineIdSetupFlags, machine_id_setup};
use sd_basic::mkdir::{mkdir_p_label, mkdir_parents_label};
use sd_basic::mount_util::{make_mount_point, mount_nofollow_verbose};
use sd_basic::os_util::{os_release_pretty_name, os_release_support_ended, parse_os_release};
use sd_basic::path_lookup::xdg_user_runtime_dir;
use sd_basic::path_util::path_equal;
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_bool, proc_cmdline_get_key};
use sd_basic::process_util::{make_reaper_process, prctl_safe, proc_set_nnp};
use sd_basic::random_util::{random_pool_size, random_write_entropy};
use sd_basic::runtime_scope::RuntimeScope;
use sd_basic::sd_messages::{
    SD_MESSAGE_CORE_CAPABILITY_BOUNDING, SD_MESSAGE_CORE_CAPABILITY_BOUNDING_USER,
    SD_MESSAGE_CORE_DISABLE_PRIVILEGES, SD_MESSAGE_CORE_NO_XDGDIR_PATH,
};
use sd_basic::seccomp_util::{is_seccomp_available, seccomp_restrict_archs};
use sd_basic::stat_util::dir_is_empty;
use sd_basic::string_util::strverscmp_improved;
use sd_basic::terminal_util::{
    FALLBACK_TERM, open_terminal, query_term_for_tty, reset_dev_console_fd, terminal_detach_session,
};
use sd_basic::time::{NSEC_INFINITY, format_timestamp, timespec_store};
use sd_basic::umask_util::UmaskGuard;
use sd_basic::user_util::{GID_INVALID, UID_INVALID, uid_to_name};
use sd_basic::virt::{Virtualization, detect_virtualization, in_container};
use sd_basic::watchdog::watchdog_set_device;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno, log_full,
    log_full_errno, log_info, log_notice, log_struct_errno, log_warning, log_warning_errno,
};
use sd_shared::build::{PROJECT_VERSION_FULL, SYSTEMD_FEATURES};
use systemd_core::apparmor_setup::mac_apparmor_setup;
use systemd_core::clock_warp::clock_reset_timewarp;
use systemd_core::crash_handler::install_crash_handler;
use systemd_core::ima_setup::ima_setup;
use systemd_core::import_creds::import_credentials;
use systemd_core::ipe_setup::ipe_setup;
use systemd_core::manager::update_first_boot_file;
use systemd_core::selinux_setup::mac_selinux_setup;
use systemd_core::show_status::{ShowStatusFlags, show_status_on, status_printf};
use systemd_core::smack_setup::mac_smack_setup;

use crate::arguments::{Action, Arguments};
use crate::limits::{
    bump_file_max_and_nr_open, bump_unix_max_dgram_qlen, update_cpu_affinity, update_numa_policy,
};
use crate::shutdown::write_boot_or_shutdown_osc;
use crate::{OrMessage, Systemd, is_pid1};

/// Returns whether a policy was loaded.
pub fn initialize_security(error_message: &mut Option<&'static str>) -> Result<bool> {
    let selinux = mac_selinux_setup().or_message(error_message, "Failed to load SELinux policy")?;
    let smack = mac_smack_setup().or_message(error_message, "Failed to load SMACK policy")?;
    mac_apparmor_setup().or_message(error_message, "Failed to load AppArmor policy")?;
    ima_setup().or_message(error_message, "Failed to load IMA policy")?;
    ipe_setup().or_message(error_message, "Failed to load IPE policy")?;
    Ok(selinux || smack)
}

/// The very first call of settimeofday() warps the clock. If the hardware clock runs in local time
/// that is what we want, but only if so.
pub fn initialize_clock_timewarp() {
    if clock_is_localtime(None) == Ok(true) {
        match clock_set_timezone() {
            Ok(min) => {
                log_info!(
                    "RTC configured in localtime, applying delta of {min} minutes to system time."
                );
            }
            Err(e) => {
                log_error_errno!(e, "Failed to apply local time delta, ignoring");
            }
        }
    } else if !in_initrd() {
        // The initrd may just not have the /etc/adjtime that says so. The time zone of the kernel is
        // left at UTC, since it cannot follow daylight saving time.
        let _ = clock_reset_timewarp();
    }
}

/// The kernel sets TERM=linux whatever /dev/console is, and HOME=/.
pub fn fixup_environment() -> Result {
    if !is_pid1() || in_container() {
        return Ok(());
    }

    let get = |key| proc_cmdline_get_key(key, ProcCmdlineFlags::empty());
    let term = match get("TERM")? {
        Some(term) => {
            for v in ["COLORTERM", "NO_COLOR"] {
                if let Some(value) = get(v)? {
                    set_unset_env(v, Some(&value), true)?;
                }
            }
            Some(term)
        }
        None => get("systemd.tty.term.console")?,
    };
    let term = term.or_else(|| query_term_for_tty("/dev/console").ok());
    set_unset_env("TERM", Some(term.as_deref().unwrap_or(FALLBACK_TERM)), true)?;

    if getenv("HOME").is_some_and(|home| path_equal(&home, "/")) {
        set_unset_env("HOME", None, true)?;
    }
    Ok(())
}

pub fn apply_clock_update(args: &Arguments) {
    if args.clock_usec == 0 || !is_pid1() {
        return;
    }
    let ts = timespec_store(args.clock_usec);
    // SAFETY: the kernel only reads the structure.
    match Errno::result(unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &raw const ts) }) {
        Ok(_) => log_info!(
            "Set system clock to {}, as specified on the kernel command line.",
            format_timestamp(args.clock_usec).unwrap_or_default()
        ),
        Err(e) => {
            log_error_errno!(
                e,
                "Failed to set system clock to time specified on kernel command line"
            );
        }
    }
}

pub fn cmdline_take_random_seed(args: &Arguments) {
    let seed = &args.random_seed;
    if seed.is_empty() || !is_pid1() {
        return;
    }
    let suggested = random_pool_size();
    if seed.len() < suggested {
        log_warning!(
            "Random seed specified on kernel command line has size {}, but {suggested} bytes required to fill entropy \
             pool.",
            seed.len()
        );
    }
    if let Err(e) = random_write_entropy(None, seed, true) {
        log_warning_errno!(
            e,
            "Failed to credit entropy specified on kernel command line, ignoring"
        );
        return;
    }
    log_notice!(
        "Successfully credited entropy passed on kernel command line.\nNote that the seed provided this way is \
         accessible to unprivileged programs. This functionality should not be used outside of testing environments."
    );
}

/// ProtectSystem=, which by default only applies to the initrd.
pub fn apply_protect_system(args: &Arguments, skip_setup: bool) {
    if skip_setup || !is_pid1() || args.protect_system == Some(false) {
        return;
    }
    if args.protect_system.is_none() && !in_initrd() {
        log_debug!("ProtectSystem=auto selected, but not running in an initrd, skipping.");
        return;
    }
    if let Err(e) = make_mount_point("/usr") {
        log_warning_errno!(e, "Failed to make /usr/ a mount point, ignoring");
        return;
    }
    let flags = MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY;
    if mount_nofollow_verbose(LOG_WARNING, None, "/usr", None, flags, None).is_ok() {
        log_info!("Successfully made /usr/ read-only.");
    }
}

fn save_console_winsize_in_environment(tty: std::os::fd::BorrowedFd<'_>) {
    use std::os::fd::AsRawFd;

    let mut ws = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the kernel only writes to `ws`, which is the structure that TIOCGWINSZ is about.
    let r = unsafe { libc::ioctl(tty.as_raw_fd(), libc::TIOCGWINSZ, &raw mut ws) };
    let set = |ws: libc::winsize| {
        if ws.ws_col == 0 && ws.ws_row == 0 {
            log_debug!("No console window size set, ignoring.");
            return Err(Errno::ENODATA);
        }
        for (name, value) in [("COLUMNS", ws.ws_col), ("LINES", ws.ws_row)] {
            set_unset_env(name, Some(&value.to_string()), true)
                .map_err(|e| log_debug_errno!(e, "Failed to set ${name}, ignoring"))?;
        }
        log_debug!(
            "Recorded console dimensions in environment: $COLUMNS={} $LINES={}.",
            ws.ws_col,
            ws.ws_row
        );
        Ok(())
    };
    let r = match Errno::result(r) {
        Ok(_) => set(ws),
        Err(e) => {
            log_debug_errno_field!(e, "Failed to acquire console window size, ignoring.");
            Err(e)
        }
    };
    if r.is_err() {
        let _ = set_unset_env("COLUMNS", None, true);
        let _ = set_unset_env("LINES", None, true);
    }
}

/// Gives up any control of the console, after making sure that it is initialized.
pub fn setup_console_terminal(args: &Arguments, skip_setup: bool) {
    if args.runtime_scope != RuntimeScope::System {
        return;
    }
    terminal_detach_session();

    if skip_setup || !is_pid1() {
        return;
    }
    match open_terminal(
        "/dev/console",
        OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
    ) {
        Ok(tty) => {
            // Plymouth may be showing pictures already, so no text mode.
            reset_dev_console_fd(tty.as_fd(), false);
            save_console_winsize_in_environment(tty.as_fd());
        }
        Err(e) => {
            log_error_errno!(e, "Failed to open /dev/console");
        }
    }
}

/// /etc/machine-id is what tells: an image has none, or one that says "uninitialized". Whoever wants
/// to provision files in /etc but have a first boot passes the ID in `$container_uuid` instead.
fn detect_first_boot() -> bool {
    match proc_cmdline_get_bool("systemd.condition_first_boot", ProcCmdlineFlags::empty()) {
        Ok(Some(first_boot)) => {
            log_full!(
                if first_boot { LOG_INFO } else { LOG_DEBUG },
                "Kernel command line argument says we are {} first boot.",
                if first_boot { "in" } else { "not in" }
            );
            return first_boot;
        }
        Ok(None) => {}
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to parse systemd.condition_first_boot= kernel command line argument, ignoring"
            );
        }
    }

    let id = read_one_line_file("/etc/machine-id");
    if id.as_ref().is_ok_and(|id| id != "uninitialized") {
        log_debug!("Detected initialized system, this is not the first boot.");
        return false;
    }
    if let Err(e) = id
        && e != Errno::ENOENT
    {
        log_warning_errno!(
            e,
            "Unexpected error while reading /etc/machine-id, assuming first boot"
        );
    }
    log_info!("Detected first boot.");
    true
}

/// Returns whether this is the first boot.
pub fn log_execution_mode(args: &Arguments) -> bool {
    let is_test = args.action == Action::Test;
    if args.runtime_scope != RuntimeScope::System {
        let uid = nix::unistd::getuid().as_raw();
        log_debug!(
            "systemd {PROJECT_VERSION_FULL} running in {}user mode for user {uid}/{}. ({SYSTEMD_FEATURES})",
            if is_test { " test" } else { "" },
            uid_to_name(uid)
        );
        return false;
    }

    log_info!(
        "systemd {PROJECT_VERSION_FULL} running in {}system mode ({SYSTEMD_FEATURES})",
        if is_test { "test " } else { "" }
    );
    if let Ok(v) = detect_virtualization()
        && v != Virtualization::None
    {
        log_info!("Detected virtualization {v}.");
    }
    let v = detect_confidential_virtualization();
    if v != ConfidentialVirtualization::None {
        log_info!("Detected confidential virtualization {v}.");
    }
    log_info!("Detected architecture {}.", uname_architecture());

    let first_boot = if in_initrd() {
        log_info!("Running in initrd.");
        false
    } else {
        detect_first_boot()
    };

    // Now, since importing credentials depends on it, and there is no manager yet.
    let _ = update_first_boot_file(first_boot);

    let release = nix::sys::utsname::uname()
        .map(|u| u.release().to_string_lossy().into_owned())
        .unwrap_or_default();
    if strverscmp_improved(&release, KERNEL_BASELINE_VERSION).is_lt() {
        log_warning!(
            "Warning! Reported kernel version {release} is older than systemd's required baseline kernel version \
             {KERNEL_BASELINE_VERSION}. Your mileage may vary."
        );
    } else {
        log_debug!("Kernel version {release}, our baseline is {KERNEL_BASELINE_VERSION}");
    }
    first_boot
}

fn os_release_status(args: &Arguments) {
    let keys = [
        "PRETTY_NAME",
        "FANCY_NAME",
        "NAME",
        "VERSION",
        "VERSION_CODENAME",
        "ANSI_COLOR",
        "SUPPORT_END",
    ];
    let [
        pretty_name,
        fancy_name,
        name,
        version,
        codename,
        ansi_color,
        support_end,
    ] = match parse_os_release(None, keys) {
        Ok(fields) => fields.map(|f| f.filter(|f| !f.is_empty())),
        Err(e) => {
            let level = if e == Errno::ENOENT {
                LOG_DEBUG
            } else {
                LOG_WARNING
            };
            log_full_errno!(level, e, "Failed to read os-release file, ignoring");
            return;
        }
    };
    let label = os_release_pretty_name(pretty_name.as_deref(), name.as_deref());
    let print = |message: &str| {
        let _ = status_printf(None, ShowStatusFlags::empty(), message);
    };

    if args.show_status.is_some_and(show_status_on) {
        if log_get_show_color() {
            let color = ansi_color.as_deref().unwrap_or("1");
            let fancy_name = fancy_name
                .and_then(|n| fancy_name_with_version(&n, version.as_deref(), codename.as_deref()))
                .unwrap_or_else(|| format!("\x1B[{color}m{label}"));
            let (h, n) = (ANSI_HIGHLIGHT, ANSI_NORMAL);
            print(&if in_initrd() {
                format!("{h}Booting initrd of {n}{fancy_name}{n}{h}.{n}")
            } else {
                format!("\n{h}Welcome to {n}{fancy_name}{n}{h}!{n}\n")
            });
        } else {
            print(&if in_initrd() {
                format!("Booting initrd of {label}...")
            } else {
                format!("\nWelcome to {label}!\n")
            });
        }
    }

    if let Some(support_end) = support_end
        && os_release_support_ended(Some(&support_end), false).is_ok_and(|(ended, _)| ended)
    {
        // The pretty name may have the version already.
        let version = version
            .filter(|_| pretty_name.is_none())
            .map(|v| format!(" version {v}"))
            .unwrap_or_default();
        let _ = status_printf(
            Some(&format!("{ANSI_HIGHLIGHT_RED}  !!  {ANSI_NORMAL}")),
            ShowStatusFlags::empty(),
            &format!(
                "This OS version ({label}{version}) is past its end-of-support date ({support_end})"
            ),
        );
    }
}

/// `None` if it is not valid, or has emoji that the locale does not. Unlike the pretty name it does
/// not contain the version.
fn fancy_name_with_version(
    fancy_name: &str,
    version: Option<&str>,
    codename: Option<&str>,
) -> Option<String> {
    let mut s = cunescape(fancy_name, UnescapeFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to unescape FANCY_NAME=, ignoring"))
        .ok()?;
    if let Some(version) = version {
        s.push_str(&format!(" {version}"));
    }
    if let Some(codename) = codename {
        s.push_str(&format!(" ({codename})"));
    }
    (!s.is_empty() && (emoji_enabled() || s.is_ascii())).then_some(s)
}

/// For services with an image of their own, updated on soft reboot.
fn setup_os_release(scope: RuntimeScope) -> Result {
    let mut src = "/etc/os-release";
    if let Err(e) = access(src, AccessFlags::F_OK) {
        if e != Errno::ENOENT {
            log_debug_errno!(e, "Failed to check if /etc/os-release exists, ignoring");
        }
        src = "/usr/lib/os-release";
    }
    let run = if scope == RuntimeScope::User {
        format!("/run/user/{}", nix::unistd::geteuid())
    } else {
        "/run".to_owned()
    };
    let dst = format!("{run}/systemd/propagate/.os-release-stage/os-release");

    mkdir_parents_label(&dst, 0o755).map_err(|e| {
        log_debug_errno!(e, "Failed to create parent directory of '{dst}', ignoring")
    })?;
    copy_file_atomic(src, &dst, 0o644, CopyFlags::MAC_CREATE | CopyFlags::REPLACE)
        .map_err(|e| log_debug_errno!(e, "Failed to copy '{src}' to '{dst}', ignoring"))
}

fn write_container_id() {
    let Some(c) = getenv("container").filter(|c| !c.is_empty()) else {
        return;
    };
    let _umask = UmaskGuard::new(0o022);
    if let Err(e) = write_string_file("/run/systemd/container", &c, WriteStringFileFlags::CREATE) {
        log_warning_errno!(e, "Failed to write /run/systemd/container, ignoring");
    }
}

impl Systemd {
    /// Some of this is for system or user managers only, and some not to be done again after a
    /// reexecution, which `skip_setup` says.
    pub fn initialize_runtime(&mut self, skip_setup: bool, first_boot: bool) -> Result {
        if self.args.action != Action::Run {
            return Ok(());
        }
        update_cpu_affinity(&self.args, skip_setup);
        update_numa_policy(&self.args, skip_setup);

        if self.args.runtime_scope == RuntimeScope::System {
            install_crash_handler();
            if !skip_setup {
                self.setup_system(first_boot)?;
            }
            watchdog_set_device(self.args.watchdog_device.as_deref());
            self.drop_privileges()?;
        } else {
            let p = xdg_user_runtime_dir(Some("/systemd"))
                .map_err(|e| {
                    log_struct_errno!(
                        LOG_EMERG,
                        e,
                        ["MESSAGE_ID" => SD_MESSAGE_CORE_NO_XDGDIR_PATH],
                        "Failed to determine $XDG_RUNTIME_DIR path"
                    )
                })
                .or_message(&mut self.error_message, "$XDG_RUNTIME_DIR is not set")?;
            // mount_setup() does this in the system manager.
            if !skip_setup {
                let _ = mkdir_p_label(&p, 0o755);
                let _ = make_inaccessible_nodes(Some(&p), UID_INVALID, GID_INVALID);
                propagate_os_release(RuntimeScope::User);
            }
        }

        // Only user managers can have any. They are for sd-executor, and services shall not inherit them
        // without being asked. The permitted and effective sets, which we need, are not affected.
        match capability_get_ambient() {
            Ok(set) => self.saved_ambient_set = set,
            Err(e) => {
                log_warning_errno!(e, "Failed to save ambient capabilities, ignoring");
            }
        }
        if let Err(e) = capability_ambient_set_apply(0, false) {
            log_warning_errno!(e, "Failed to reset ambient capability set, ignoring");
        }

        if self.args.timer_slack_nsec != NSEC_INFINITY
            && let Err(e) = prctl_safe(libc::PR_SET_TIMERSLACK, self.args.timer_slack_nsec, 0, 0, 0)
        {
            log_warning_errno!(e, "Failed to adjust timer slack, ignoring");
        }

        if !self.args.syscall_archs.is_empty() && is_seccomp_available() {
            seccomp_restrict_archs(&self.args.syscall_archs)
                .map_err(|e| {
                    log_error_errno!(e, "Failed to enforce system call architecture restriction")
                })
                .or_message(
                    &mut self.error_message,
                    "Failed to set syscall architectures",
                )?;
        }

        if let Err(e) = make_reaper_process(true) {
            log_warning_errno!(e, "Failed to make us a subreaper, ignoring");
        }
        self.bump_rlimit_nofile();
        self.bump_rlimit_memlock();
        Ok(())
    }

    fn setup_system(&mut self, first_boot: bool) -> Result {
        if dir_is_empty("/usr", true) == Ok(true) {
            self.error_message =
                Some("Refusing to run in unsupported environment where /usr/ is not populated");
            return Err(Errno::ENOEXEC);
        }

        // Before the machine ID, which may be a credential.
        let _ = import_credentials();

        os_release_status(&self.args);

        let mut flags = MachineIdSetupFlags::empty();
        flags.set(MachineIdSetupFlags::FORCE_TRANSIENT, first_boot);
        flags.set(
            MachineIdSetupFlags::FORCE_FIRMWARE,
            self.args.machine_id_from_firmware,
        );
        let _ = machine_id_setup(None, self.args.machine_id, flags);

        let _ = hostname_setup(true);
        let _ = loopback_setup();
        bump_unix_max_dgram_qlen();
        bump_file_max_and_nr_open();
        write_container_id();
        write_boot_or_shutdown_osc("boot");
        propagate_os_release(RuntimeScope::System);
        Ok(())
    }

    fn drop_privileges(&mut self) -> Result {
        let keep = self.args.capability_bounding_set;
        if !cap_test_all(keep) {
            capability_bounding_set_drop_usermode(keep)
                .map_err(|e| {
                    log_struct_errno!(
                        LOG_EMERG,
                        e,
                        ["MESSAGE_ID" => SD_MESSAGE_CORE_CAPABILITY_BOUNDING_USER],
                        "Failed to drop capability bounding set of usermode helpers"
                    )
                })
                .or_message(
                    &mut self.error_message,
                    "Failed to drop capability bounding set of usermode helpers",
                )?;
            capability_bounding_set_drop(keep, true)
                .map_err(|e| {
                    log_struct_errno!(
                        LOG_EMERG,
                        e,
                        ["MESSAGE_ID" => SD_MESSAGE_CORE_CAPABILITY_BOUNDING],
                        "Failed to drop capability bounding set"
                    )
                })
                .or_message(
                    &mut self.error_message,
                    "Failed to drop capability bounding set",
                )?;
        }
        if self.args.no_new_privs {
            proc_set_nnp()
                .map_err(|e| {
                    log_struct_errno!(
                        LOG_EMERG,
                        e,
                        ["MESSAGE_ID" => SD_MESSAGE_CORE_DISABLE_PRIVILEGES],
                        "Failed to disable new privileges"
                    )
                })
                .or_message(&mut self.error_message, "Failed to disable new privileges")?;
        }
        Ok(())
    }
}

fn propagate_os_release(scope: RuntimeScope) {
    if let Err(e) = setup_os_release(scope) {
        log_warning_errno!(e, "Failed to copy os-release for propagation, ignoring");
    }
}
