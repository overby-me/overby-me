//! The resolver daemon.

sd_basic::link_shared_library!();

sd_basic::dlopen_notes! {
    recommended: "libcrypto.so.4", "libidn2.so.0", "libselinux.so.1", "libssl.so.4";
}

use std::ffi::OsString;
use std::process::ExitCode;

use resolved::bus::BUS_OBJECTS;
use resolved::manager::{Manager, manager_free, manager_new, manager_start};
use resolved::resolv_conf::{manager_check_resolv_conf, manager_write_resolv_conf};
use sd_basic::capability_util::{CAP_NET_BIND_SERVICE, CAP_NET_RAW, drop_privileges};
use sd_basic::daemon_util::{NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE, notify_start};
use sd_basic::label_util::mac_init;
use sd_basic::mkdir::{MkdirFlags, mkdir_safe_label};
use sd_basic::user_util::{UserCredsFlags, get_user_creds_ids};
use sd_basic::{Result, log_error_errno};
use sd_daemon_shared::daemon::event_loop;
use sd_daemon_shared::service_util::{
    OPTION_GROUPS_BUS, service_cli, service_command, service_parse_argv,
};
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::verbs::{Cli, Item};

const USER: &str = "systemd-resolve";

static ITEMS: &[Item<()>] = &[service_command(
    &["systemd-resolved"],
    "Provide name resolution with caching using DNS, mDNS, LLMNR.",
    &["systemd-resolved.service(8)"],
    OPTION_GROUPS_BUS,
)];
static CLI: Cli<()> = service_cli(ITEMS);

/// If we are not root we assume that somebody else has done this for us.
fn become_resolve_user() -> Result {
    let (_, uid, gid) = get_user_creds_ids(USER, UserCredsFlags::empty())
        .map_err(|e| log_error_errno!(e, "Cannot resolve user name {USER}"))?;

    // The directory where resolv.conf will live, which only root can create.
    mkdir_safe_label(
        "/run/systemd/resolve",
        0o755,
        uid,
        gid,
        MkdirFlags::WARN_MODE,
    )
    .map_err(|e| log_error_errno!(e, "Could not create runtime directory"))?;

    // For SO_BINDTODEVICE and for port 53.
    let keep = 1u64 << CAP_NET_RAW | 1u64 << CAP_NET_BIND_SERVICE;
    drop_privileges(uid, gid, keep).map_err(|e| log_error_errno!(e, "Failed to drop privileges"))
}

fn manager_run(m: &mut Manager) -> Result<i32> {
    manager_start(m).map_err(|e| log_error_errno!(e, "Failed to start manager"))?;

    // Write a default resolv.conf to avoid a dangling symlink.
    let _ = manager_write_resolv_conf(m);
    let _ = manager_check_resolv_conf(m);

    let _stopping = notify_start(NOTIFY_READY_MESSAGE, NOTIFY_STOPPING_MESSAGE);
    event_loop(m).map_err(|e| log_error_errno!(e, "Event loop failed"))?;
    Ok(0)
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    if !service_parse_argv(&CLI, &BUS_OBJECTS, None, argv)? {
        return Ok(0);
    }

    // SAFETY: cannot fail.
    unsafe { libc::umask(0o022) };
    mac_init()?;
    if nix::unistd::getuid().is_root() {
        become_resolve_user()?;
    }

    let mut m = manager_new().map_err(|e| log_error_errno!(e, "Could not create manager"))?;
    let r = manager_run(&mut m);
    manager_free(m);
    r
}

fn main() -> ExitCode {
    main_function(run)
}
