//! `src/basic/ansi-color.c`: whether and how to color output. Nothing in here
//! may log, since the logging functions ask it how to.

use std::sync::atomic::{AtomicU8, Ordering};

use crate::env_util::getenv;
use crate::string_table;

string_table! {
    pub enum ColorMode {
        Off = "off",
        C16 = "16",
        C256 = "256",
        C24Bit = "24bit",
        // The ones above are fixed, the ones below leave the decision whether
        // there are colors at all to the environment.
        Auto16 = "auto-16",
        Auto256 = "auto-256",
        Auto24Bit = "auto-24bit",
        True = "true",
    }
}

const UNKNOWN: u8 = u8::MAX;
static COLOR_MODE: AtomicU8 = AtomicU8::new(UNKNOWN);
static ON_TTY: AtomicU8 = AtomicU8::new(UNKNOWN);
static ON_DEV_NULL: AtomicU8 = AtomicU8::new(UNKNOWN);

/// The answer from the first time, so that it is still the same after a pager took our place.
fn remembered(cache: &AtomicU8, determine: impl FnOnce() -> bool) -> bool {
    match cache.load(Ordering::Relaxed) {
        UNKNOWN => {
            let b = determine();
            cache.store(b.into(), Ordering::Relaxed);
            b
        }
        b => b != 0,
    }
}

pub const ANSI_NORMAL: &str = "\x1b[0m";
pub const ANSI_HIGHLIGHT: &str = "\x1b[0;1;39m";
pub const ANSI_RED: &str = "\x1b[0;31m";
pub const ANSI_HIGHLIGHT_RED: &str = "\x1b[0;1;31m";
pub const ANSI_HIGHLIGHT_YELLOW: &str = "\x1b[0;1;38:5:185m";
pub const ANSI_GREEN: &str = "\x1b[0;32m";
pub const ANSI_BRIGHT_GREEN: &str = "\x1b[0;92m";
/// Upstream's `ANSI_OK_COLOR`.
pub const ANSI_OK_COLOR: &str = "\x1b[0;32m";

/// What `$SYSTEMD_COLORS` asks for.
pub fn parse_systemd_colors() -> Option<ColorMode> {
    let e = getenv("SYSTEMD_COLORS")?;
    ColorMode::from_string(&e).or_else(|| match e.to_ascii_lowercase().as_str() {
        "1" | "yes" | "y" | "t" | "on" => Some(ColorMode::True),
        "0" | "no" | "n" | "false" | "f" => Some(ColorMode::Off),
        _ => None,
    })
}

/// A terminal that was hung up reports `EIO`, but is a terminal all the same.
fn is_tty(fd: i32) -> bool {
    // SAFETY: accepts any number.
    unsafe { libc::isatty(fd) == 1 || crate::Errno::last() == crate::Errno::EIO }
}

/// Both outputs, since a pipe on either means that somebody else reads along.
pub fn on_tty() -> bool {
    remembered(&ON_TTY, || {
        is_tty(libc::STDOUT_FILENO) && is_tty(libc::STDERR_FILENO)
    })
}

fn on_dev_null() -> bool {
    use std::os::fd::BorrowedFd;
    remembered(&ON_DEV_NULL, || {
        // SAFETY: only used for fstat(), which fails if there is no such descriptor.
        let stat = |fd| unsafe { nix::sys::stat::fstat(BorrowedFd::borrow_raw(fd)) };
        let Ok(null) = nix::sys::stat::stat("/dev/null") else {
            return false;
        };
        [libc::STDOUT_FILENO, libc::STDERR_FILENO]
            .into_iter()
            .all(|fd| stat(fd).is_ok_and(|st| (st.st_dev, st.st_ino) == (null.st_dev, null.st_ino)))
    })
}

pub fn getenv_terminal_is_dumb() -> bool {
    getenv("TERM").is_none_or(|t| t == "dumb")
}

pub fn terminal_is_dumb() -> bool {
    (!on_tty() && !on_dev_null()) || getenv_terminal_is_dumb()
}

fn determine_color_mode() -> ColorMode {
    let explicit = parse_systemd_colors();
    if let Some(m) = explicit
        && m <= ColorMode::C24Bit
    {
        return m;
    }
    if explicit != Some(ColorMode::True) {
        if getenv("NO_COLOR").is_some() {
            return ColorMode::Off;
        }
        // PID 1 does not keep the console open, so there is no terminal to
        // check for.
        if if std::process::id() == 1 {
            getenv_terminal_is_dumb()
        } else {
            terminal_is_dumb()
        } {
            return ColorMode::Off;
        }
    }
    match explicit {
        Some(ColorMode::Auto16) => ColorMode::C16,
        Some(ColorMode::Auto256) => ColorMode::C256,
        Some(ColorMode::Auto24Bit) => ColorMode::C24Bit,
        _ => match getenv("COLORTERM").as_deref() {
            Some("truecolor" | "24bit") => ColorMode::C24Bit,
            // The Linux console has 16 colors only, but maps these to them.
            _ => ColorMode::C256,
        },
    }
}

/// One of the fixed modes. Determined once.
pub fn get_color_mode() -> ColorMode {
    if let Some(m) = ColorMode::ALL.get(usize::from(COLOR_MODE.load(Ordering::Relaxed))) {
        return *m;
    }
    let m = determine_color_mode();
    COLOR_MODE.store(m as u8, Ordering::Relaxed);
    m
}

/// After the environment or standard output changed.
pub fn reset_ansi_feature_caches() {
    COLOR_MODE.store(UNKNOWN, Ordering::Relaxed);
    ON_TTY.store(UNKNOWN, Ordering::Relaxed);
    ON_DEV_NULL.store(UNKNOWN, Ordering::Relaxed);
}

pub fn colors_enabled() -> bool {
    get_color_mode() != ColorMode::Off
}

pub fn underline_enabled() -> bool {
    colors_enabled() && getenv("TERM").is_none_or(|t| t != "linux")
}

macro_rules! ansi_functions {
    ($($name:ident $sequence:literal)*) => {
        $(
            /// Empty unless colors are enabled.
            pub fn $name() -> &'static str {
                if colors_enabled() { concat!("\x1b[", $sequence, "m") } else { "" }
            }
        )*
    };
}

ansi_functions! {
    ansi_normal "0"
    ansi_highlight "0;1;39"
    ansi_black "0;30"
    ansi_red "0;31"
    ansi_green "0;32"
    ansi_yellow "0;33"
    ansi_blue "0;34"
    ansi_magenta "0;35"
    ansi_cyan "0;36"
    ansi_white "0;37"
    ansi_bright_black "0;90"
    ansi_bright_red "0;91"
    ansi_bright_green "0;92"
    ansi_bright_yellow "0;93"
    ansi_bright_blue "0;94"
    ansi_bright_magenta "0;95"
    ansi_bright_cyan "0;96"
    ansi_bright_white "0;97"
    ansi_highlight_black "0;1;30"
    ansi_highlight_red "0;1;31"
    ansi_highlight_green "0;1;32"
    ansi_highlight_blue "0;1;34"
    ansi_highlight_magenta "0;1;35"
    ansi_highlight_cyan "0;1;36"
    ansi_highlight_white "0;1;37"
}

macro_rules! ansi_functions_256 {
    ($($name:ident $sequence:literal $fallback:literal)*) => {
        $(
            /// With more than 16 colors a sequence is preceded by its fallback,
            /// for terminals that do not understand it.
            pub fn $name() -> &'static str {
                match get_color_mode() {
                    ColorMode::Off => "",
                    ColorMode::C16 => concat!("\x1b[", $fallback, "m"),
                    ColorMode::C256 => concat!("\x1b[", $fallback, "m\x1b[", $sequence, "m"),
                    _ => concat!("\x1b[", $sequence, "m"),
                }
            }
        )*
    };
}

ansi_functions_256! {
    ansi_grey "0;38:5:245" "0;90"
    ansi_highlight_yellow "0;1;38:5:185" "0;1;33"
    ansi_highlight_yellow4 "0;1;38:5:100" "0;1;33"
    ansi_highlight_grey "0;1;38:5:245" "0;1;90"
}

pub fn ansi_highlight_green_red(b: bool) -> &'static str {
    if b {
        ansi_highlight_green()
    } else {
        ansi_highlight_red()
    }
}

pub fn ansi_underline() -> &'static str {
    if underline_enabled() { "\x1b[0;4m" } else { "" }
}

pub fn ansi_add_underline() -> &'static str {
    if underline_enabled() { "\x1b[4m" } else { "" }
}

pub fn ansi_italics() -> &'static str {
    if underline_enabled() { "\x1b[0;3m" } else { "" }
}

pub fn ansi_add_italics() -> &'static str {
    if underline_enabled() { "\x1b[3m" } else { "" }
}

pub fn ansi_add_underline_grey() -> &'static str {
    match (underline_enabled(), colors_enabled()) {
        (false, _) => "",
        (true, false) => "\x1b[4m",
        (true, true) => "\x1b[4m\x1b[58:5:245m",
    }
}

macro_rules! ansi_functions_underline {
    ($($name:ident $plain:ident $sequence:literal $fallback:expr;)*) => {
        $(
            /// Without the underline where that is not supported.
            pub fn $name() -> &'static str {
                let fallback: Option<[&'static str; 2]> = $fallback;
                match (get_color_mode(), fallback) {
                    _ if !underline_enabled() => $plain(),
                    (ColorMode::C16, Some([only, _])) => only,
                    (ColorMode::C256, Some([_, both])) => both,
                    _ => concat!("\x1b[", $sequence, "m"),
                }
            }
        )*
    };
}

ansi_functions_underline! {
    ansi_highlight_underline ansi_highlight "0;1;4" None;
    ansi_grey_underline ansi_grey "0;4;38:5:245" Some(["\x1b[0;4;90m", "\x1b[0;4;90m\x1b[0;4;38:5:245m"]);
    ansi_highlight_red_underline ansi_highlight_red "0;1;4;31" None;
    ansi_highlight_green_underline ansi_highlight_green "0;1;4;32" None;
    ansi_highlight_yellow_underline ansi_highlight_yellow "0;1;4;38:5:185"
        Some(["\x1b[0;1;4;33m", "\x1b[0;1;4;33m\x1b[0;1;4;38:5:185m"]);
    ansi_highlight_blue_underline ansi_highlight_blue "0;1;4;34" None;
    ansi_highlight_magenta_underline ansi_highlight_magenta "0;1;4;35" None;
    ansi_highlight_grey_underline ansi_highlight_grey "0;1;4;38:5:245"
        Some(["\x1b[0;1;4;90m", "\x1b[0;1;4;90m\x1b[0;1;4;38:5:245m"]);
}

/// Whether this is a list of numbers, so that `\x1b[%sm` with it cannot do anything unexpected.
pub fn looks_like_ansi_color_code(s: &str) -> bool {
    s.split(';')
        .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_codes() {
        for s in ["0", "0;31", "0;1;38;5;185"] {
            assert!(looks_like_ansi_color_code(s), "{s}");
        }
        for s in ["", ";", "1;", ";1", "1;;2", "1m", "38:5:1", "1 "] {
            assert!(!looks_like_ansi_color_code(s), "{s}");
        }
    }
}
