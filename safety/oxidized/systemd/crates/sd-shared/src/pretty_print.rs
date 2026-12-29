//! `src/shared/pretty-print.c`

use std::io::BufRead;
use std::os::fd::AsRawFd;

use sd_basic::color_util::{hsv_to_rgb, rgb_to_hsv};
use sd_basic::conf_files::{ConfFile, ConfFilesFlags, conf_file_new, conf_files_list_strv_full};
use sd_basic::config::{LIBDIR, PREFIX_IS_USR};
use sd_basic::const_concat;
use sd_basic::env_util::getenv_bool;
use sd_basic::log::log_enabled;
use sd_basic::path_util::{path_equal, path_is_absolute, path_make_absolute_cwd};
use sd_basic::string_util::{COMMENTS, WHITESPACE};
use sd_basic::{Errno, Result, log_debug, log_debug_errno, log_error_errno};

use crate::ansi_color::{
    ANSI_OSC, ANSI_ST, ansi_grey, ansi_grey_underline, ansi_highlight_blue, ansi_highlight_cyan,
    ansi_highlight_green, ansi_highlight_grey, ansi_highlight_magenta, ansi_highlight_red,
    ansi_normal, colors_enabled, on_tty, terminal_is_dumb, underline_enabled,
};

use sd_basic::terminal_util::{columns, get_default_background_color};

pub fn urlify_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("SYSTEMD_URLIFY")
            .ok()
            .and_then(|e| sd_basic::parse_util::parse_boolean(&e).ok())
            .unwrap_or_else(colors_enabled)
    })
}

/// Turns the text into a link if the terminal supports that.
pub fn terminal_urlify(url: &str, text: &str) -> String {
    let text = if text.is_empty() { url } else { text };
    // OSC sequences may only contain printable ASCII, and terminals limit their length.
    let suitable = url.len() <= 2000 && url.bytes().all(|b| (32..127).contains(&b));
    if urlify_enabled() && suitable {
        format!("{ANSI_OSC}8;;{url}{ANSI_ST}{text}{ANSI_OSC}8;;{ANSI_ST}")
    } else {
        text.to_string()
    }
}

pub fn file_url_from_path(path: &str) -> Result<String> {
    let absolute = if path_is_absolute(path) {
        path.to_string()
    } else {
        path_make_absolute_cwd(path)?
    };
    // Terminals want the host in the URL, and compare it with what the kernel says.
    let nodename = nix::sys::utsname::uname()?
        .nodename()
        .to_string_lossy()
        .into_owned();
    Ok(format!("file://{nodename}{absolute}"))
}

pub fn terminal_urlify_path(path: &str, text: Option<&str>) -> Result<String> {
    if path.is_empty() {
        return Err(Errno::EINVAL);
    }
    let text = text.filter(|t| !t.is_empty()).unwrap_or(path);
    if !urlify_enabled() {
        return Ok(text.to_string());
    }
    Ok(terminal_urlify(&file_url_from_path(path)?, text))
}

/// A link to a man page, given as "page(section)" or as both parts.
pub fn terminal_urlify_man(page: &str, section: Option<&str>, suffix: &str) -> String {
    let page = section.map_or_else(|| page.to_string(), |s| format!("{page}({s})"));
    terminal_urlify(&format!("man:{page}"), &format!("{page}{suffix}"))
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct CatFlags: u32 {
        const CONFIG_OFF = 0;
        const CONFIG_ON = 1 << 0;
        const FORMAT_HAS_SECTIONS = 1 << 1;
        /// Leave out comments and empty lines.
        const TLDR = 1 << 2;
    }
}

fn cat_file(c: &ConfFile, newline: &mut bool, flags: CatFlags) -> Result {
    if std::mem::replace(newline, true) {
        println!();
    }

    let link = terminal_urlify_path(&c.resolved_path, None)
        .map_err(|e| log_error_errno!(e, "Failed to urlify path \"{}\"", c.resolved_path))?;
    let source = if path_equal(&c.original_path, &c.resolved_path) {
        String::new()
    } else {
        format!("{} -> ", c.original_path)
    };
    println!("{}# {source}{link}{}", ansi_highlight_blue(), ansi_normal());

    let fd = c.fd.as_ref().ok_or(Errno::ENOENT)?;
    let file = std::fs::File::open(format!("/proc/self/fd/{}", fd.as_raw_fd()))
        .map_err(|e| log_error_errno!(e, "Failed to open \"{}\"", c.resolved_path))?;

    let tldr = flags.contains(CatFlags::TLDR);
    let sections = flags.contains(CatFlags::FORMAT_HAS_SECTIONS);
    let (mut section, mut old_section) = (None::<String>, None::<String>);
    let mut continued = false;
    for line in std::io::BufReader::new(file).split(b'\n') {
        let line =
            line.map_err(|e| log_error_errno!(e, "Failed to read \"{}\"", c.resolved_path))?;
        let line = String::from_utf8_lossy(&line).into_owned();
        let l = line.trim_start_matches(|c| WHITESPACE.contains(c));

        if l.starts_with(|c| COMMENTS.contains(c)) {
            if !tldr {
                println!("{}{line}{}", ansi_highlight_grey(), ansi_normal());
            }
            continue;
        }
        if tldr && (l.is_empty() || l == "\\") {
            continue;
        }
        if sections && l.starts_with('[') && !continued {
            if tldr {
                section = Some(line);
            } else {
                println!("{}{line}{}", ansi_highlight_cyan(), ansi_normal());
            }
            continue;
        }

        // The header of a section is only of interest if something follows.
        if let Some(s) = section.take() {
            if old_section.as_ref() != Some(&s) {
                println!("{}{s}{}", ansi_highlight_cyan(), ansi_normal());
            }
            old_section = Some(s);
        }

        let escaped = line.bytes().rev().take_while(|b| *b == b'\\').count() % 2 == 1;
        let shown = if escaped {
            format!(
                "{}{}\\{}",
                &line[..line.len() - 1],
                ansi_highlight_red(),
                ansi_normal()
            )
        } else {
            line
        };
        match shown.split_once('=') {
            Some((directive, value)) if sections && !continued => {
                println!(
                    "{}{directive}={}{value}",
                    ansi_highlight_green(),
                    ansi_normal()
                );
            }
            _ => println!("{shown}"),
        }
        continued = escaped;
    }
    Ok(())
}

pub fn cat_files_full(file: Option<&ConfFile>, dropins: &[ConfFile], flags: CatFlags) -> Result {
    let mut newline = false;
    let mut ret = file.map_or(Ok(()), |f| cat_file(f, &mut newline, flags));
    for c in dropins {
        ret = ret.and(cat_file(c, &mut newline, flags));
    }
    ret
}

fn cat_file_by_path(path: &str, newline: &mut bool, flags: CatFlags) -> Result {
    match conf_file_new(
        path,
        None,
        ConfFilesFlags::REGULAR | ConfFilesFlags::FILTER_MASKED | ConfFilesFlags::WARN,
    ) {
        Ok(c) => cat_file(&c, newline, flags),
        Err(Errno::ERFKILL) => {
            if std::mem::replace(newline, true) {
                println!();
            }
            println!(
                "{}# {path} is a mask.{}",
                ansi_highlight_magenta(),
                ansi_normal()
            );
            Ok(())
        }
        Err(e) => Err(e),
    }
}

pub fn cat_files(file: Option<&str>, dropins: &[String], flags: CatFlags) -> Result {
    let mut newline = false;
    let mut ret = file.map_or(Ok(()), |f| cat_file_by_path(f, &mut newline, flags));
    for path in dropins {
        ret = ret.and(cat_file_by_path(path, &mut newline, flags));
    }
    ret
}

/// The parameters of an ANSI sequence for our background color with the given hue.
pub fn terminal_tint_color(hue: f64) -> Result<String> {
    let (red, green, blue) = get_default_background_color()
        .map_err(|e| log_debug_errno!(e, "Unable to get terminal background color"))?;
    let (_, _, v) = rgb_to_hsv(red, green, blue);
    // Not much of a color if the background is bright, and not so dark that one does not see it.
    let s = if v > 50.0 { 25.0 } else { 75.0 };
    let (r, g, b) = hsv_to_rgb(hue, s, v.max(20.0));
    Ok(format!("48;2;{r};{g};{b}"))
}

pub fn shall_tint_background() -> bool {
    static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| match getenv_bool("SYSTEMD_TINT_BACKGROUND") {
        Ok(b) => b,
        Err(Errno::ENXIO) => true,
        Err(e) => {
            log_debug_errno!(
                e,
                "Failed to parse $SYSTEMD_TINT_BACKGROUND, leaving background tinting enabled"
            );
            true
        }
    })
}

/// A line that is invisible once it is copied from the terminal.
pub fn print_separator() {
    if underline_enabled() {
        print!(
            "{}{:w$}{}\n\n",
            ansi_grey_underline(),
            "",
            ansi_normal(),
            w = columns() as usize
        );
    } else {
        print!("\n\n");
    }
}

/// `CONF_PATHS("")`
pub const CONF_PATH_PREFIXES: &[&str] = if PREFIX_IS_USR {
    &["/etc/", "/run/", "/usr/local/lib/", "/usr/lib/"]
} else {
    &[
        "/etc/",
        "/run/",
        "/usr/local/lib/",
        "/usr/lib/",
        const_concat!(LIBDIR, "/"),
    ]
};

/// Shows a configuration file with its drop-ins, or all files of a `.d`
/// directory, from all the places they may be in.
pub fn conf_files_cat(root: Option<&str>, name: &str, mut flags: CatFlags) -> Result {
    // environment.d includes /etc/environment, hence it has a main file.
    let name = if path_equal(name, "environment.d") {
        "environment"
    } else {
        name
    };
    let n = name.trim_end_matches('/');

    let mut prefixes = CONF_PATH_PREFIXES;
    let mut is_collection = n.ends_with(".d");
    let extension = match n {
        "udev/hwdb.d" => ".hwdb",
        "udev/rules.d" => ".rules",
        "kernel/install.d" => ".install",
        "systemd/ntp-units.d" => ".list",
        "systemd/relabel-extra.d" => {
            prefixes = &["/run/"];
            ".relabel"
        }
        "systemd/system-preset" | "systemd/user-preset" | "systemd/initrd-preset" => {
            is_collection = true;
            ".preset"
        }
        _ => ".conf",
    };

    let dirs: Vec<String> = prefixes
        .iter()
        .map(|p| format!("{p}{name}{}", if is_collection { "" } else { ".d" }))
        .collect();
    if log_enabled(sd_basic::log::LOG_DEBUG) {
        let root = root.unwrap_or("");
        log_debug!("Looking for configuration in:");
        if !is_collection {
            for p in prefixes {
                log_debug!("   {root}{p}{name}");
            }
        }
        for d in &dirs {
            log_debug!("   {root}{d}/*{extension}");
        }
    }

    let mut main = None;
    if !is_collection {
        for p in prefixes {
            let path = format!("{p}{name}");
            match conf_file_new(
                &path,
                root,
                ConfFilesFlags::REGULAR | ConfFilesFlags::FILTER_MASKED,
            ) {
                Ok(c) => {
                    main = Some(c);
                    break;
                }
                Err(Errno::ERFKILL) => break,
                Err(_) => {}
            }
        }
        if main.is_none() {
            println!(
                "{}# Main configuration file {name} not found{}",
                ansi_highlight_magenta(),
                ansi_normal()
            );
        }
    }

    let dropins = conf_files_list_strv_full(
        Some(extension),
        root,
        ConfFilesFlags::REGULAR | ConfFilesFlags::FILTER_MASKED | ConfFilesFlags::WARN,
        &dirs,
    )
    .map_err(|e| log_error_errno!(e, "Failed to query file list"))?;

    if is_collection {
        flags |= CatFlags::FORMAT_HAS_SECTIONS;
    }
    cat_files_full(main.as_ref(), &dropins, flags)
}

fn progress_bar(prefix: Option<&str>, percentage: f64) -> String {
    use sd_basic::ansi_color::{ColorMode, ansi_highlight, get_color_mode};
    use sd_basic::glyph_util::{Glyph, glyph};
    use sd_basic::utf8::utf8_console_width;

    let mut s = String::from("\r");
    if let Some(prefix) = prefix {
        s += prefix;
        s.push(' ');
    }

    if !terminal_is_dumb() {
        // The progress indication of the Windows Terminal, which most others ignore. See
        // https://conemu.github.io/en/AnsiEscapeCodes.html#ConEmu_specific_OSC
        s += &format!("{ANSI_OSC}9;4;1;{}{ANSI_ST}", percentage.ceil() as u32);

        let prefix_width = prefix
            .and_then(utf8_console_width)
            .map_or(1, |width| width + 1);
        let prefix_width = u32::try_from(prefix_width).unwrap_or(u32::MAX);
        let length = columns().saturating_sub(prefix_width.saturating_add(6));
        if length > 5 && (0.0..=100.0).contains(&percentage) {
            let p = (f64::from(length) * percentage / 100.0) as u32;
            let mut separator_done = false;
            s += ansi_highlight_green();
            for i in 0..length {
                if i <= p {
                    if get_color_mode() == ColorMode::C24Bit {
                        let z = if i == 0 {
                            0.0
                        } else {
                            f64::from(i) / f64::from(p) * 100.0
                        };
                        let (r, g, b) = hsv_to_rgb(145.0, z, 33.0 + z * 2.0 / 3.0);
                        s += &format!("\x1B[38;2;{r};{g};{b}m");
                    }
                    s += glyph(Glyph::HorizontalFat);
                } else if i + 1 < length && !separator_done {
                    s += ansi_normal();
                    s.push(' ');
                    separator_done = true;
                    s += ansi_grey();
                } else {
                    s += glyph(Glyph::HorizontalDotted);
                }
            }
            s += ansi_normal();
            s.push(' ');
        }
    }

    s += &format!("{}{percentage:3.0}%{}", ansi_highlight(), ansi_normal());
    if !terminal_is_dumb() {
        s += "\x1B[K";
    }
    s.push('\r');
    s
}

/// In one piece, since standard error is not buffered. Does nothing without a terminal.
pub fn draw_progress_bar(prefix: Option<&str>, percentage: f64) {
    if on_tty() {
        let _ = std::io::Write::write_all(
            &mut std::io::stderr(),
            progress_bar(prefix, percentage).as_bytes(),
        );
    }
}

pub fn clear_progress_bar(prefix: Option<&str>) {
    if !on_tty() {
        return;
    }
    let s = if terminal_is_dumb() {
        let width = match prefix {
            Some(prefix) => sd_basic::utf8::utf8_console_width(prefix).unwrap_or(0) + 5,
            None => (columns() as usize).saturating_sub(1),
        };
        format!("\r{}\r", " ".repeat(width))
    } else {
        format!("\r{ANSI_OSC}9;4;0;{ANSI_ST}\x1B[K\r")
    };
    let _ = std::io::Write::write_all(&mut std::io::stderr(), s.as_bytes());
}

#[cfg(test)]
#[path = "tests/pretty_print.rs"]
mod tests;
