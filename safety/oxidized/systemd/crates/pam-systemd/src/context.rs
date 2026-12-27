//! What is known about a session before it is registered.

use std::os::fd::AsFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixStream};

use sd_basic::errno::errno_of;
use sd_basic::fs_util::readlink_value;
use sd_basic::hostname_util::is_localhost;
use sd_basic::log::{LOG_DEBUG, LOG_WARNING};
use sd_basic::path_util::{filename_is_valid, skip_dev_prefix};
use sd_basic::socket_address::getpeercred;
use sd_basic::terminal_util::{get_ctty_devnr, vtnr_from_tty};
use sd_basic::{Errno, Result};
use sd_userdb::{UserDisposition, UserRecord};

#[derive(Clone, Debug, Default)]
pub struct SessionContext {
    pub service: Option<String>,
    pub type_: Option<String>,
    pub class: Option<String>,
    pub desktop: Option<String>,
    pub seat: Option<String>,
    pub vtnr: u32,
    pub tty: Option<String>,
    pub display: Option<String>,
    pub extra_device_access: Vec<String>,
    pub remote: bool,
    pub remote_user: Option<String>,
    pub remote_host: Option<String>,
    pub memory_max: Option<String>,
    pub tasks_max: Option<String>,
    pub cpu_weight: Option<String>,
    pub io_weight: Option<String>,
    pub runtime_max_sec: Option<String>,
    pub area: Option<String>,
    pub incomplete: bool,
}

fn is_empty(s: &Option<String>) -> bool {
    s.as_ref().is_none_or(String::is_empty)
}

fn set(s: &mut Option<String>, value: &str) {
    *s = Some(value.to_owned());
}

fn set_if_empty(s: &mut Option<String>, value: &str) {
    if is_empty(s) {
        set(s, value);
    }
}

/// The digits after the colon of a local X11 display.
pub fn local_display_number(display: &str) -> Option<&str> {
    let rest = display.strip_prefix(':')?;
    let n = rest.bytes().take_while(u8::is_ascii_digit).count();
    (n > 0).then(|| &rest[..n])
}

fn socket_from_display(display: &str) -> Result<UnixStream> {
    let path = format!(
        "/tmp/.X11-unix/X{}",
        local_display_number(display).ok_or(Errno::EINVAL)?
    );
    let abstract_name = SocketAddr::from_abstract_name(&path).map_err(|e| errno_of(&e))?;
    match UnixStream::connect_addr(&abstract_name).map_err(|e| errno_of(&e)) {
        Err(Errno::ECONNREFUSED) => UnixStream::connect(&path).map_err(|e| errno_of(&e)),
        r => r,
    }
}

/// The virtual terminal of an X server, which is the controlling one of the process at the other end of its socket.
fn get_vtnr_from_display(display: &str) -> Result<u32> {
    let fd = socket_from_display(display)?;
    let ctty = get_ctty_devnr(getpeercred(fd.as_fd())?.pid)?;
    vtnr_from_tty(&readlink_value(&format!(
        "/sys/dev/char/{}:{}",
        libc::major(ctty),
        libc::minor(ctty)
    ))?)
}

/// Fills in what is missing. `log` gets the level and the message.
pub fn session_context_mangle(c: &mut SessionContext, ur: &UserRecord, log: &dyn Fn(i32, &str)) {
    let system_user = matches!(
        ur.disposition(),
        Some(UserDisposition::Intrinsic | UserDisposition::System | UserDisposition::Dynamic)
    );

    if c.service.as_deref() == Some("systemd-user") {
        set(&mut c.type_, "unspecified");
        set_if_empty(
            &mut c.class,
            if system_user {
                "manager-early"
            } else {
                "manager"
            },
        );
        c.tty = None;
    } else if c.tty.as_ref().is_some_and(|t| t.contains(':')) {
        // That is an X11 display, which was put there to be in utmp.
        let tty = c.tty.take();
        if is_empty(&c.display) {
            c.display = tty;
        }
    } else if c.tty.as_deref() == Some("cron") {
        // cron has no terminal, but some modules insist on PAM_TTY being set.
        set(&mut c.type_, "unspecified");
        set_if_empty(&mut c.class, "background");
        c.tty = None;
    } else if c.tty.as_deref() == Some("ssh") {
        // The same. It opens the session before it knows whether there will be a terminal, so we never get to know.
        set(&mut c.type_, "tty");
        set_if_empty(&mut c.class, "user");
        c.tty = None;
    } else if let Some(tty) = &mut c.tty {
        *tty = skip_dev_prefix(tty).to_owned();
    }

    if c.vtnr == 0
        && let Some(display) = c.display.as_ref().filter(|d| !d.is_empty())
        && (is_empty(&c.seat) || c.seat.as_deref() == Some("seat0"))
        && let Ok(vtnr) = get_vtnr_from_display(display)
    {
        set_if_empty(&mut c.seat, "seat0");
        c.vtnr = vtnr;
    }

    if let Some(seat) = c.seat.as_ref().filter(|s| *s != "seat0")
        && c.vtnr != 0
    {
        log(
            LOG_DEBUG,
            &format!("Ignoring vtnr {} for {seat} which is not seat0.", c.vtnr),
        );
        c.vtnr = 0;
    }

    if is_empty(&c.type_) {
        let type_ = if !is_empty(&c.display) {
            "x11"
        } else if !is_empty(&c.tty) {
            "tty"
        } else {
            "unspecified"
        };
        log(
            LOG_DEBUG,
            &format!("Automatically chose session type '{type_}'."),
        );
        set(&mut c.type_, type_);
    }

    if c.area.is_none() {
        c.area = ur.default_area.clone();
    }
    if let Some(area) = c
        .area
        .as_ref()
        .filter(|a| !a.is_empty() && !filename_is_valid(a))
    {
        log(
            LOG_WARNING,
            &format!("Specified area '{area}' is not a valid filename, ignoring area request."),
        );
        c.area = None;
    }

    if is_empty(&c.class) {
        let type_ = c.type_.as_deref().unwrap_or_default();
        let background = type_ == "unspecified";
        let class = if system_user {
            // Root may log in on a terminal before anybody else may. A service manager is only for graphical sessions.
            // logind does much the same, but we need to know the class below.
            match background {
                true => "background-light",
                false if ur.is_root() => "user-early",
                false if matches!(type_, "x11" | "wayland" | "mir") => "user",
                false => "user-light",
            }
        } else if ur.disposition() == Some(UserDisposition::Regular) && !is_empty(&c.area) {
            // There are no service managers for areas.
            if background {
                "background-light"
            } else {
                "user-light"
            }
        } else if background {
            "background"
        } else {
            "user"
        };
        log(
            LOG_DEBUG,
            &format!("Automatically chose session class '{class}'."),
        );
        set(&mut c.class, class);
    }

    if c.incomplete {
        match c.class.as_deref() {
            Some("user") => set(&mut c.class, "user-incomplete"),
            class => log(
                LOG_WARNING,
                &format!(
                    "PAM session of class '{}' is incomplete, which is not supported, ignoring.",
                    class.unwrap_or_default()
                ),
            ),
        }
    }

    c.remote = c
        .remote_host
        .as_ref()
        .is_some_and(|h| !h.is_empty() && !is_localhost(h));
}
