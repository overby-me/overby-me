//! systemd-vconsole-setup: `src/vconsole/vconsole-setup.c`

sd_basic::link_shared_library!();

mod console_ioctl;

use std::ffi::{CString, OsString};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::process::ExitCode;

use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, umask};
use nix::unistd::{AccessFlags, access};
use sd_basic::config::{KBD_LOADKEYS, KBD_SETFONT};
use sd_basic::creds_util::read_credential_strings_many;
use sd_basic::env_file::parse_env_file;
use sd_basic::errno::{errno_is_device_absent, errno_is_not_supported};
use sd_basic::fileio::{WriteStringFileFlags, write_string_file};
use sd_basic::io_util::loop_write;
use sd_basic::locale_util::is_locale_utf8;
use sd_basic::parse_util::safe_atou;
use sd_basic::percent_util::parse_percent_unbounded;
use sd_basic::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_get_key_many};
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork, pidref_wait_for_terminate_and_check,
};
use sd_basic::terminal_util::{lock_dev_console, open_terminal, tcgetattr, tcsetattr};
use sd_basic::vconsole_util::vconsole_keymap_from_efi;
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_debug_errno_field, log_error_errno, log_notice,
    log_notice_errno_field, log_warning, log_warning_errno,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function_with_positive_failure};

use console_ioctl::{ConsoleFont, K_UNICODE, K_XLATE, KD_TEXT};

const SYSTEMD_DEFAULT_KEYMAP: &str = "us";

const EXIT_SUCCESS: i32 = 0;
const EXIT_FAILURE: i32 = 1;
/// From sysexits.h
const EX_OSERR: i32 = 71;

/// The highest number a virtual console can have.
const MAX_NR_CONSOLES: u32 = 63;

#[derive(Default)]
struct Context {
    keymap: Option<String>,
    keymap_toggle: Option<String>,
    font: Option<String>,
    font_map: Option<String>,
    font_unimap: Option<String>,
    /// In percent
    font_scale: Option<i32>,
}

fn parse_font_scale(s: &str) -> Result<i32> {
    match safe_atou(s) {
        // What parse_percent_unbounded() has room for.
        Ok(u) => i32::try_from(u)
            .ok()
            .and_then(|u| u.checked_mul(100))
            .ok_or(Errno::ERANGE),
        Err(_) => parse_percent_unbounded(s),
    }
}

impl Context {
    /// In the order keymap, its toggle, font, its map and its Unicode map, scale. `what` is for the
    /// error message.
    fn from_values(values: [Option<String>; 6], what: &str) -> Self {
        let [
            keymap,
            keymap_toggle,
            font,
            font_map,
            font_unimap,
            font_scale,
        ] = values;
        let font_scale = font_scale.and_then(|s| {
            parse_font_scale(&s)
                .inspect_err(|e| {
                    log_warning_errno!(*e, "Failed to parse {what}, ignoring");
                })
                .ok()
        });
        Self {
            keymap,
            keymap_toggle,
            font,
            font_map,
            font_unimap,
            font_scale,
        }
    }

    /// What `src` has takes precedence over what is here.
    fn merge(&mut self, src: Self) {
        self.keymap = src.keymap.or(self.keymap.take());
        self.keymap_toggle = src.keymap_toggle.or(self.keymap_toggle.take());
        self.font = src.font.or(self.font.take());
        self.font_map = src.font_map.or(self.font_map.take());
        self.font_unimap = src.font_unimap.or(self.font_unimap.take());
        self.font_scale = src.font_scale.or(self.font_scale);
    }

    fn read_efi(&mut self) -> Result {
        match vconsole_keymap_from_efi()? {
            Some(keymap) => self.keymap = Some(keymap),
            None => log_debug!(
                "No vconsole keymap matches firmware-provided keyboard layout, ignoring."
            ),
        }
        Ok(())
    }

    fn read_creds(&mut self) {
        let names = [
            "vconsole.keymap",
            "vconsole.keymap_toggle",
            "vconsole.font",
            "vconsole.font_map",
            "vconsole.font_unimap",
            "vconsole.font_scale",
        ];
        let mut values = [const { None }; 6];
        if let Err(e) = read_credential_strings_many(names, &mut values) {
            log_warning_errno!(e, "Failed to import credentials, ignoring");
        }
        self.merge(Self::from_values(values, "vconsole.font_scale credential"));
    }

    fn read_env(&mut self) -> Result {
        let keys = [
            "KEYMAP",
            "KEYMAP_TOGGLE",
            "FONT",
            "FONT_MAP",
            "FONT_UNIMAP",
            "FONT_SCALE",
        ];
        let values = parse_env_file("/etc/vconsole.conf", keys).inspect_err(|e| {
            if *e != Errno::ENOENT {
                log_warning_errno!(*e, "Failed to read /etc/vconsole.conf, ignoring");
            }
        })?;
        self.merge(Self::from_values(
            values,
            "FONT_SCALE= in /etc/vconsole.conf",
        ));
        Ok(())
    }

    fn read_proc_cmdline(&mut self) -> Result {
        let keys = [
            "vconsole.keymap",
            "vconsole.keymap_toggle",
            "vconsole.font",
            "vconsole.font_map",
            "vconsole.font_unimap",
            "vconsole.font_scale",
            // Old names
            "vconsole.keymap.toggle",
            "vconsole.font.map",
            "vconsole.font.unimap",
        ];
        let [
            keymap,
            keymap_toggle,
            font,
            font_map,
            font_unimap,
            font_scale,
            old_keymap_toggle,
            old_font_map,
            old_font_unimap,
        ] = proc_cmdline_get_key_many(ProcCmdlineFlags::STRIP_RD_PREFIX, &keys).inspect_err(
            |e| {
                if *e != Errno::ENOENT {
                    log_warning_errno!(*e, "Failed to read /proc/cmdline, ignoring");
                }
            },
        )?;
        self.merge(Self::from_values(
            [
                keymap,
                keymap_toggle.or(old_keymap_toggle),
                font,
                font_map.or(old_font_map),
                font_unimap.or(old_font_unimap),
                font_scale,
            ],
            "vconsole.font_scale from /proc/cmdline",
        ));
        Ok(())
    }

    /// From the lowest priority to the highest. Whatever is wrong with one of them has been logged.
    fn load_config() -> Self {
        let mut c = Self::default();
        let _ = c.read_efi();
        c.read_creds();
        let _ = c.read_env();
        let _ = c.read_proc_cmdline();
        c
    }
}

/// The value unless it is empty, which stands for not being set.
fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

fn verify_vc_allocation(idx: u32) -> Result {
    access(format!("/dev/vcs{idx}").as_str(), AccessFlags::F_OK)
}

/// `EBUSY` unless keys are translated to characters. In other modes, most likely a graphical session
/// uses the console, which we would disturb.
/// See <https://lists.freedesktop.org/archives/systemd-devel/2013-February/008573.html>
fn verify_vc_kbmode(fd: BorrowedFd) -> Result {
    match console_ioctl::keyboard_mode(fd)? {
        K_XLATE | K_UNICODE => Ok(()),
        _ => Err(Errno::EBUSY),
    }
}

/// `EBUSY` in graphics mode, in which the kernel refuses to change the font.
fn verify_vc_display_mode(fd: BorrowedFd) -> Result {
    match console_ioctl::display_mode(fd)? {
        KD_TEXT => Ok(()),
        _ => Err(Errno::EBUSY),
    }
}

fn enable_disable(b: bool) -> &'static str {
    if b { "enable" } else { "disable" }
}

fn toggle_utf8_vc(name: &str, fd: BorrowedFd, utf8: bool) -> Result {
    let what = enable_disable(utf8);
    console_ioctl::set_keyboard_mode(fd, if utf8 { K_UNICODE } else { K_XLATE })
        .map_err(|e| log_warning_errno!(e, "Failed to {what} UTF-8 kbdmode on {name}"))?;
    loop_write(fd, if utf8 { "\x1b%G" } else { "\x1b%@" })
        .map_err(|e| log_warning_errno!(e, "Failed to {what} UTF-8 term processing on {name}"))?;
    tcgetattr(fd)
        .and_then(|mut tc| {
            if utf8 {
                tc.c_iflag |= libc::IUTF8;
            } else {
                tc.c_iflag &= !libc::IUTF8;
            }
            tcsetattr(fd, &tc)
        })
        .map_err(|e| log_warning_errno!(e, "Failed to {what} iutf8 flag on {name}"))?;
    log_debug!("UTF-8 kbdmode {what}d on {name}");
    Ok(())
}

fn toggle_utf8_sysfs(utf8: bool) -> Result {
    let what = enable_disable(utf8);
    write_string_file(
        "/sys/module/vt/parameters/default_utf8",
        if utf8 { "1" } else { "0" },
        WriteStringFileFlags::DISABLE_BUFFER,
    )
    .map_err(|e| log_warning_errno!(e, "Failed to {what} sysfs UTF-8 flag"))?;
    log_debug!("Sysfs UTF-8 flag {what}d");
    Ok(())
}

/// Whether the program is there. If not that is no error, but nothing gets set up.
fn have_program(path: &str, purpose: &str) -> Result<bool> {
    match access(path, AccessFlags::X_OK) {
        Ok(()) => Ok(true),
        Err(Errno::ENOENT) => {
            log_notice!("'{path}' is not available, skipping {purpose} setup.");
            Ok(false)
        }
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to check if '{path}' is available"
        )),
    }
}

/// Returns the exit status.
fn run_program(name: &str, args: &[&str], flags: WaitFlags) -> Result<i32> {
    log_debug!("Executing \"{}\"...", args.join(" "));
    let argv = args
        .iter()
        .map(|a| CString::new(*a).map_err(|_e| Errno::EINVAL))
        .collect::<Result<Vec<_>>>()?;

    let fork_flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::LOG;
    match pidref_safe_fork(name, fork_flags)? {
        ForkResult::Parent(child) => {
            pidref_wait_for_terminate_and_check(Some(args[0]), &child, flags)
        }
        ForkResult::Child(_) => {
            let _ = nix::unistd::execv(&argv[0], &argv);
            // SAFETY: ends the process at once, since the exit handlers are the parent's.
            unsafe { libc::_exit(EXIT_FAILURE) }
        }
    }
}

/// Returns whether anything was done.
fn keyboard_load_and_wait(vc: &str, c: &Context, utf8: bool) -> Result<bool> {
    let keymap = non_empty(&c.keymap).unwrap_or(SYSTEMD_DEFAULT_KEYMAP);
    if keymap == "@kernel" || !have_program(KBD_LOADKEYS, "keyboard mapping")? {
        return Ok(false);
    }

    let mut args = vec![KBD_LOADKEYS, "-q", "-C", vc];
    if utf8 {
        args.push("-u");
    }
    args.push(keymap);
    args.extend(non_empty(&c.keymap_toggle));
    match run_program("(loadkeys)", &args, WaitFlags::LOG)? {
        EXIT_SUCCESS => Ok(true),
        _ => Err(Errno::EPROTO),
    }
}

/// Returns whether anything was done.
fn font_load_and_wait(fd: BorrowedFd, vc: &str, c: &Context) -> Result<bool> {
    // Fonts can only be shown as they are, or twice as big.
    let double = match c.font_scale {
        None => false,
        Some(requested) => {
            let font_scale = if requested < 150 { 100 } else { 200 };
            if font_scale != requested {
                log_debug!("Font scale {requested}% is requested, clamped to {font_scale}%");
            }
            font_scale == 200
        }
    };
    let (font, font_map, font_unimap) = (
        non_empty(&c.font),
        non_empty(&c.font_map),
        non_empty(&c.font_unimap),
    );
    if font.is_none() && font_map.is_none() && font_unimap.is_none() && !double {
        return Ok(false);
    }
    if !have_program(KBD_SETFONT, "console font")? {
        return Ok(false);
    }

    match verify_vc_display_mode(fd) {
        Ok(()) => {}
        // verify_source_vc() has told about it already.
        Err(e @ Errno::EBUSY) => {
            log_debug_errno_field!(
                e,
                "Virtual console {vc} is not in KD_TEXT, skipping font setup."
            );
            return Ok(false);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check display mode of '{vc}'"
            ));
        }
    }
    // Early on, this can be the dummy console, which has no fonts.
    match console_ioctl::font_metadata(fd) {
        Ok(_) => {}
        Err(e) if errno_is_not_supported(e) => {
            log_notice!("'{vc}' has no font support, skipping.");
            return Ok(false);
        }
        Err(e) => {
            return Err(log_error_errno!(
                e,
                "Failed to check '{vc}' has font support"
            ));
        }
    }

    let mut args = vec![KBD_SETFONT, "-C", vc];
    if double {
        args.push("-d");
    }
    if let Some(font_map) = font_map {
        args.extend(["-m", font_map]);
    }
    if let Some(font_unimap) = font_unimap {
        args.extend(["-u", font_unimap]);
    }
    args.extend(font);
    match run_program("(setfont)", &args, WaitFlags::LOG_ABNORMAL)? {
        EXIT_SUCCESS => Ok(true),
        EX_OSERR => {
            log_notice!("{KBD_SETFONT} failed with a \"system error\" (EX_OSERR), ignoring.");
            Ok(false)
        }
        r => Err(log_error_synthetic!(
            Errno::EPROTO,
            "{KBD_SETFONT} failed with exit status {r}."
        )),
    }
}

/// The font of a console, with the table that maps Unicode to its characters.
fn read_font(src_fd: BorrowedFd) -> Option<ConsoleFont> {
    let metadata = console_ioctl::font_metadata(src_fd)
        .inspect_err(|e| {
            log_warning_errno!(
                *e,
                "KD_FONT_OP_GET failed while trying to get the font metadata"
            );
        })
        .ok()?;
    if !metadata.is_valid() {
        log_warning!(
            "Invalid font metadata - width: {} (max 32), height: {} (max 32), count: {} (max 512)",
            metadata.width,
            metadata.height,
            metadata.charcount
        );
        return None;
    }
    let mut font = console_ioctl::font_data(src_fd, metadata)
        .inspect_err(|e| {
            log_warning_errno!(
                *e,
                "KD_FONT_OP_GET failed while trying to read the font data"
            );
        })
        .ok()?;
    font.unipairs = console_ioctl::unicode_map(src_fd)
        .inspect_err(|e| {
            log_warning_errno!(
                *e,
                "GIO_UNIMAP failed while trying to read unicode mappings"
            );
        })
        .ok()?;
    Some(font)
}

fn copy_font(font: &mut ConsoleFont, fd: BorrowedFd, i: u32) {
    if let Err(e) = verify_vc_display_mode(fd) {
        log_debug_errno_field!(e, "KD_FONT_OP_SET skipped: tty{i} is not in text mode");
        return;
    }
    if let Err(e) = console_ioctl::set_font(fd, font) {
        log_warning_errno!(
            e,
            "KD_FONT_OP_SET failed, fonts will not be copied to tty{i}"
        );
        return;
    }
    if let Err(e) = console_ioctl::clear_unicode_map(fd) {
        log_warning_errno!(
            e,
            "PIO_UNIMAPCLR failed, unimaps might be incorrect for tty{i}"
        );
        return;
    }
    if let Err(e) = console_ioctl::set_unicode_map(fd, &mut font.unipairs) {
        log_warning_errno!(
            e,
            "PIO_UNIMAP failed, unimaps might be incorrect for tty{i}"
        );
        return;
    }
    log_debug!("Font and unimap successfully copied to /dev/tty{i}");
}

/// A new console has the font of the one it is made from. This takes care of those that are there
/// already, also when the service is started again with another font.
fn setup_remaining_vcs(src_fd: BorrowedFd, src_idx: u32, utf8: bool) {
    let mut font = read_font(src_fd);
    if font.is_none() {
        log_warning!("Fonts will not be copied to remaining consoles");
    }

    for i in (1..=MAX_NR_CONSOLES).filter(|i| *i != src_idx) {
        if verify_vc_allocation(i).is_err() {
            continue;
        }
        let ttyname = format!("/dev/tty{i}");
        let fd = match open_vc(&ttyname) {
            Ok(fd) => fd,
            Err(e) => {
                log_warning_errno!(e, "Unable to open tty{i}, fonts will not be copied");
                continue;
            }
        };
        if verify_vc_kbmode(fd.as_fd()).is_err() {
            continue;
        }
        let _ = toggle_utf8_vc(&ttyname, fd.as_fd(), utf8);
        if let Some(font) = &mut font {
            copy_font(font, fd.as_fd(), i);
        }
    }
}

fn open_vc(path: &str) -> Result<OwnedFd> {
    open_terminal(path, OFlag::O_RDWR | OFlag::O_CLOEXEC | OFlag::O_NOCTTY)
}

/// What to configure.
struct SourceVc {
    fd: OwnedFd,
    path: String,
    /// None if it was given on the command line, then the others do not follow it.
    idx: Option<u32>,
}

/// The first console that can be configured. `EBUSY` if there are some, but others use them all, and
/// `ENOENT` if there is none.
fn find_source_vc() -> Result<SourceVc> {
    // Not to be able to open one says more than that it is busy, or that it does not exist.
    let mut err: Option<Errno> = None;
    for i in 1..=MAX_NR_CONSOLES {
        if let Err(e) = verify_vc_allocation(i) {
            log_debug_errno!(e, "VC {i} existence check failed, skipping");
            err = err.or(Some(e));
            continue;
        }
        let path = format!("/dev/tty{i}");
        let fd = match open_vc(&path) {
            Ok(fd) => fd,
            Err(e) => {
                log_debug_errno!(e, "Failed to open terminal {path}, ignoring");
                if matches!(err, None | Some(Errno::EBUSY | Errno::ENOENT)) {
                    err = Some(e);
                }
                continue;
            }
        };
        let r = verify_vc_kbmode(fd.as_fd())
            .inspect_err(|e| {
                log_debug_errno!(*e, "Failed to check VC {path} keyboard mode");
            })
            .and_then(|()| {
                verify_vc_display_mode(fd.as_fd()).inspect_err(|e| {
                    log_debug_errno!(*e, "Failed to check VC {path} display mode");
                })
            });
        if let Err(e) = r {
            if matches!(err, None | Some(Errno::ENOENT)) {
                err = Some(e);
            }
            continue;
        }
        log_debug!("Selecting {path} as source console");
        return Ok(SourceVc {
            fd,
            path,
            idx: Some(i),
        });
    }
    Err(err.unwrap_or(Errno::ENOENT))
}

fn verify_source_vc(src_vc: &str) -> Result<SourceVc> {
    let fd = open_vc(src_vc).map_err(|e| log_error_errno!(e, "Failed to open {src_vc}"))?;
    console_ioctl::foreground_console(fd.as_fd())
        .map_err(|e| log_error_errno!(e, "Device {src_vc} is not a virtual console"))?;
    console_ioctl::active_console(fd.as_fd())
        .and_then(|active| verify_vc_allocation(active.into()))
        .map_err(|e| log_error_errno!(e, "Virtual console {src_vc} is not allocated"))?;
    verify_vc_kbmode(fd.as_fd()).map_err(|e| {
        log_error_errno!(e, "Virtual console {src_vc} is not in K_XLATE or K_UNICODE")
    })?;
    // The rest can still be set up, but setfont(8) ignores this silently.
    if let Err(e) = verify_vc_display_mode(fd.as_fd()) {
        log_notice_errno_field!(
            e,
            "Virtual console {src_vc} is not in KD_TEXT, font settings likely won't be applied."
        );
    }
    Ok(SourceVc {
        fd,
        path: src_vc.to_owned(),
        idx: None,
    })
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "main_function() hands over the arguments"
)]
fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    umask(Mode::from_bits_truncate(0o022));

    let source = match argv.get(1) {
        Some(vc) => Some(verify_source_vc(&vc.to_string_lossy())?),
        None => match find_source_vc() {
            Ok(source) => Some(source),
            Err(Errno::EBUSY) => None,
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "No virtual console that can be configured found"
                ));
            }
        },
    };

    let utf8 = is_locale_utf8();
    let _ = toggle_utf8_sysfs(utf8);

    // During boot a splash screen may be on the only one there is, which we leave alone.
    let Some(SourceVc { fd, path: vc, idx }) = source else {
        log_notice!(
            "All allocated virtual consoles are busy, will not configure key mapping and font."
        );
        return Ok(EXIT_SUCCESS);
    };

    let c = Context::load_config();

    // Services with TTYVHangup=yes reset the terminal, which must not happen in between.
    let _lock = match lock_dev_console() {
        Ok(lock) => Some(lock),
        Err(e) if errno_is_device_absent(e) => {
            log_debug_errno!(
                e,
                "Device /dev/console does not exist, proceeding without lock"
            );
            None
        }
        Err(e) => {
            log_warning_errno!(e, "Failed to lock /dev/console, proceeding without lock");
            None
        }
    };

    let _ = toggle_utf8_vc(&vc, fd.as_fd(), utf8);
    let setfont_status = font_load_and_wait(fd.as_fd(), &vc, &c);
    let loadkeys_status = keyboard_load_and_wait(&vc, &c, utf8);

    if let Some(idx) = idx {
        match setfont_status {
            Ok(true) => setup_remaining_vcs(fd.as_fd(), idx, utf8),
            Ok(false) => log_notice!(
                "Configuration of first virtual console was skipped, ignoring remaining ones."
            ),
            Err(_) => log_warning!(
                "Configuration of first virtual console failed, ignoring remaining ones."
            ),
        }
    }
    Ok(if setfont_status.is_ok() && loadkeys_status.is_ok() {
        EXIT_SUCCESS
    } else {
        EXIT_FAILURE
    })
}

fn main() -> ExitCode {
    main_function_with_positive_failure(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_scale() {
        assert_eq!(parse_font_scale("1"), Ok(100));
        assert_eq!(parse_font_scale("2"), Ok(200));
        assert_eq!(parse_font_scale("150%"), Ok(150));
        assert_eq!(parse_font_scale("21474836"), Ok(2_147_483_600));
        assert_eq!(parse_font_scale("21474837"), Err(Errno::ERANGE));
        assert!(parse_font_scale("big").is_err());
    }

    #[test]
    fn later_sources_replace_only_what_they_have() {
        let values = |keymap: Option<&str>, font: Option<&str>, scale: Option<&str>| {
            let own = |s: Option<&str>| s.map(str::to_owned);
            let v = [own(keymap), None, own(font), None, None, own(scale)];
            Context::from_values(v, "test")
        };
        let mut c = values(Some("de"), Some("a"), Some("2"));
        c.merge(values(None, Some("b"), Some("junk")));
        assert_eq!(c.keymap.as_deref(), Some("de"));
        assert_eq!(c.font.as_deref(), Some("b"));
        assert_eq!(c.font_scale, Some(200));

        // The empty string is a value, which then stands for the default.
        c.merge(values(Some(""), None, None));
        assert_eq!(c.keymap.as_deref(), Some(""));
        assert_eq!(non_empty(&c.keymap), None);
    }
}
