//! `src/locale/localed-util.c`: reading and writing the settings.

use std::fs::File;
use std::io::{BufReader, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};

use nix::fcntl::{OFlag, open};
use nix::sys::stat::{Mode, fstat};
use sd_basic::env_file::{load_env_file, parse_env_file_fd, write_vconsole_conf};
use sd_basic::errno::{errno_of, strerror};
use sd_basic::escape::cescape;
use sd_basic::extract_word::ExtractFlags;
use sd_basic::fd_util::{AT_FDCWD, fd_reopen};
use sd_basic::fileio::{LONG_LINE_MAX, read_stripped_line};
use sd_basic::kbd_util::keymap_exists;
use sd_basic::locale_setup::{
    LocaleContext, LocaleLoadFlags, etc_vconsole_conf, locale_context_load,
};
use sd_basic::log::{LOG_DEBUG, LOG_NOTICE};
use sd_basic::mkdir::mkdir_p_label;
use sd_basic::stat_util::{FileStat, stat_inode_unmodified};
use sd_basic::string_util::first_word;
use sd_basic::strv::strv_split_full;
use sd_basic::tmpfile_util::fopen_temporary;
use sd_basic::vconsole_util::{
    VCContext, X11Context, vconsole_serialize, x11_context_empty_to_null, x11_context_is_safe,
    x11_context_isempty,
};
use sd_basic::{Errno, Result, log_debug, log_full, log_full_errno, log_full_errno_field};
use sd_bus::Error;
use sd_bus::names::{SD_BUS_ERROR_FAILED, SD_BUS_ERROR_INVALID_ARGS};
use sd_xkb::{Names, Paths, check_names};

const X11_KEYBOARD_CONF: &str = "/etc/X11/xorg.conf.d/00-keyboard.conf";

/// The error is what to tell a client.
pub fn x11_context_verify_and_warn(
    xc: &X11Context,
    log_level: i32,
) -> std::result::Result<(), Error> {
    if !x11_context_is_safe(xc) {
        log_full!(log_level, "Invalid X11 keyboard layout.");
        return Err(Error::new(
            SD_BUS_ERROR_INVALID_ARGS,
            "Invalid X11 keyboard layout.",
        ));
    }
    let names = Names {
        rules: "",
        model: xc.model.as_deref().unwrap_or_default(),
        layout: xc.layout.as_deref().unwrap_or_default(),
        variant: xc.variant.as_deref().unwrap_or_default(),
        options: xc.options.as_deref().unwrap_or_default(),
    };
    match check_names(&names, Paths::default(), &|message| {
        log_debug!("libxkbcommon: {message}");
    }) {
        Ok(()) => Ok(()),
        Err(Errno::EOPNOTSUPP) => {
            log_full_errno_field!(
                log_level.max(LOG_NOTICE),
                Errno::EOPNOTSUPP,
                "Cannot verify if new keymap is correct, xkeyboard-config unavailable."
            );
            Ok(())
        }
        Err(e) => {
            let s = |s: &Option<String>| s.clone().unwrap_or_default();
            log_full_errno!(
                log_level,
                e,
                "Cannot compile XKB keymap for x11 keyboard layout (model='{}' / layout='{}' / variant='{}' / \
                 options='{}')",
                s(&xc.model),
                s(&xc.layout),
                s(&xc.variant),
                s(&xc.options)
            );
            Err(Error::from_errno(
                e,
                "Specified keymap cannot be compiled, refusing as invalid.",
            ))
        }
    }
}

pub fn x11_context_verify(xc: &X11Context) -> Result {
    x11_context_verify_and_warn(xc, LOG_DEBUG).map_err(|e| e.errno())
}

fn verify_keymap(keymap: &str, log_level: i32) -> std::result::Result<(), Error> {
    match keymap_exists(keymap) {
        Ok(true) => Ok(()),
        Ok(false) => {
            let message = format!("Keymap {} is not installed.", cescape(keymap));
            log_full!(log_level, "{message}");
            Err(Error::new(SD_BUS_ERROR_FAILED, message))
        }
        Err(e) => {
            let message = format!("Failed to check keymap {}", cescape(keymap));
            log_full_errno!(log_level, e, "{message}");
            Err(Error::from_errno(e, format!("{message}: {}", strerror(e))))
        }
    }
}

pub fn vc_context_verify_and_warn(
    vc: &VCContext,
    log_level: i32,
) -> std::result::Result<(), Error> {
    [&vc.keymap, &vc.toggle]
        .into_iter()
        .flatten()
        .try_for_each(|keymap| verify_keymap(keymap, log_level))
}

fn vc_context_verify(vc: &VCContext) -> Result {
    vc_context_verify_and_warn(vc, LOG_DEBUG).map_err(|e| e.errno())
}

/// What is configured, and the files it was read from.
#[derive(Default)]
pub struct Settings {
    pub locale: LocaleContext,
    /// `None` if there is no file.
    x11_stat: Option<FileStat>,
    vc_stat: Option<FileStat>,
    pub x11_from_xorg: X11Context,
    pub x11_from_vc: X11Context,
    pub vc: VCContext,
}

/// Opens the file unless it is still the one that `old` is about, which the first result says.
fn open_if_modified(
    path: &str,
    old: Option<&FileStat>,
) -> Result<(bool, Option<(OwnedFd, FileStat)>)> {
    let fd = match open(path, OFlag::O_CLOEXEC | OFlag::O_PATH, Mode::empty()) {
        Ok(fd) => fd,
        Err(Errno::ENOENT) => return Ok((true, None)),
        Err(e) => return Err(e),
    };
    let st = fstat(&fd)?;
    if old.is_some_and(|old| stat_inode_unmodified(old, &st)) {
        return Ok((false, None));
    }
    Ok((true, Some((fd, st))))
}

fn unlink(path: &str) -> Result {
    match nix::unistd::unlink(path) {
        Err(Errno::ENOENT) => Ok(()),
        r => r,
    }
}

impl Settings {
    /// `context_get_x11_context()`: what is in /etc/vconsole.conf comes first.
    pub fn x11(&self) -> &X11Context {
        if x11_context_isempty(&self.x11_from_vc) && !x11_context_isempty(&self.x11_from_xorg) {
            &self.x11_from_xorg
        } else {
            &self.x11_from_vc
        }
    }

    pub fn locale_read_data(&mut self) -> Result {
        let flags =
            LocaleLoadFlags::LOCALE_CONF | LocaleLoadFlags::ENVIRONMENT | LocaleLoadFlags::SIMPLIFY;
        locale_context_load(&mut self.locale, flags)
    }

    /// Settings that are not valid are treated as if there were none.
    pub fn vconsole_read_data(&mut self) -> Result {
        let path = etc_vconsole_conf();
        let (modified, file) = open_if_modified(path, self.vc_stat.as_ref())?;
        if !modified {
            return Ok(());
        }
        let (mut vc, mut xc) = (VCContext::default(), X11Context::default());
        self.vc_stat = None;
        if let Some((fd, st)) = file {
            let keys = [
                "KEYMAP",
                "KEYMAP_TOGGLE",
                "XKBLAYOUT",
                "XKBMODEL",
                "XKBVARIANT",
                "XKBOPTIONS",
            ];
            let [keymap, toggle, layout, model, variant, options] =
                parse_env_file_fd(fd.as_fd(), path, keys)?;
            vc = VCContext { keymap, toggle };
            xc = X11Context {
                layout,
                model,
                variant,
                options,
            };
            if vc_context_verify(&vc).is_err() {
                vc = VCContext::default();
            }
            if x11_context_verify(&xc).is_err() {
                xc = X11Context::default();
            }
            self.vc_stat = Some(st);
        }
        (self.vc, self.x11_from_vc) = (vc, xc);
        Ok(())
    }

    pub fn x11_read_data(&mut self) -> Result {
        let (modified, file) = open_if_modified(X11_KEYBOARD_CONF, self.x11_stat.as_ref())?;
        if !modified {
            return Ok(());
        }
        let mut xc = X11Context::default();
        self.x11_stat = None;
        if let Some((fd, st)) = file {
            let f = File::from(fd_reopen(fd.as_fd(), OFlag::O_RDONLY | OFlag::O_CLOEXEC)?);
            xc = x11_parse(&mut BufReader::new(f))?;
            if x11_context_verify(&xc).is_err() {
                xc = X11Context::default();
            }
            self.x11_stat = Some(st);
        }
        self.x11_from_xorg = xc;
        Ok(())
    }

    pub fn vconsole_write_data(&mut self) -> Result {
        let path = etc_vconsole_conf();
        let mut l = match load_env_file(path) {
            Ok(l) => l,
            Err(Errno::ENOENT) => Vec::new(),
            Err(e) => return Err(e),
        };
        vconsole_serialize(&self.vc, self.x11(), &mut l)?;
        if l.is_empty() {
            unlink(path)?;
            self.vc_stat = None;
            return Ok(());
        }
        write_vconsole_conf(AT_FDCWD, path, &l)?;
        self.vc_stat = Some(nix::sys::stat::stat(path)?);
        Ok(())
    }

    pub fn x11_write_data(&mut self) -> Result {
        let xc = self.x11();
        if x11_context_isempty(xc) {
            unlink(X11_KEYBOARD_CONF)?;
            self.x11_stat = None;
            return Ok(());
        }

        let _ = mkdir_p_label("/etc/X11/xorg.conf.d", 0o755);
        let (mut f, temp_path) = fopen_temporary(X11_KEYBOARD_CONF)?;
        // SAFETY: a valid descriptor.
        unsafe { libc::fchmod(f.as_raw_fd(), 0o644) };
        let r = f
            .write_all(x11_format(xc).as_bytes())
            .and_then(|()| f.sync_all())
            .and_then(|()| std::fs::rename(&temp_path, X11_KEYBOARD_CONF))
            .map_err(|e| errno_of(&e));
        if let Err(e) = r {
            let _ = nix::unistd::unlink(temp_path.as_str());
            return Err(e);
        }
        self.x11_stat = Some(nix::sys::stat::stat(X11_KEYBOARD_CONF)?);
        Ok(())
    }
}

/// Reads the options of the InputClass sections, no matter which one.
fn x11_parse(f: &mut dyn std::io::BufRead) -> Result<X11Context> {
    let mut xc = X11Context::default();
    let mut in_section = false;
    while let Some(line) = read_stripped_line(f, LONG_LINE_MAX)? {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if in_section && first_word(&line, "Option").is_some() {
            let a = strv_split_full(&line, None, ExtractFlags::UNQUOTE)?;
            if let [_, name, value] = a.as_slice() {
                let p = match name.as_str() {
                    "XkbLayout" => &mut xc.layout,
                    "XkbModel" => &mut xc.model,
                    "XkbVariant" => &mut xc.variant,
                    "XkbOptions" => &mut xc.options,
                    _ => continue,
                };
                *p = Some(value.clone());
            }
        } else if !in_section && first_word(&line, "Section").is_some() {
            let a = strv_split_full(&line, None, ExtractFlags::UNQUOTE)?;
            in_section = matches!(a.as_slice(), [_, kind] if kind == "InputClass");
        } else if in_section && first_word(&line, "EndSection").is_some() {
            in_section = false;
        }
    }
    x11_context_empty_to_null(&mut xc);
    Ok(xc)
}

fn x11_format(xc: &X11Context) -> String {
    let mut s = String::from(
        "# Written by systemd-localed(8), read by systemd-localed and Xorg. It's\n\
         # probably wise not to edit this file manually. Use localectl(1) to\n\
         # update this file.\n\
         Section \"InputClass\"\n        \
         Identifier \"system-keyboard\"\n        \
         MatchIsKeyboard \"on\"\n",
    );
    let options = [
        ("XkbLayout", &xc.layout),
        ("XkbModel", &xc.model),
        ("XkbVariant", &xc.variant),
        ("XkbOptions", &xc.options),
    ];
    for (name, value) in options {
        if let Some(value) = value.as_ref().filter(|v| !v.is_empty()) {
            s += &format!("        Option \"{name}\" \"{value}\"\n");
        }
    }
    s + "EndSection\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(s: &str) -> Option<String> {
        Some(s.into())
    }

    #[test]
    fn x11_file_round_trip() {
        let xc = X11Context {
            layout: s("de,us"),
            model: s("pc105"),
            variant: s("nodeadkeys"),
            options: None,
        };
        let text = x11_format(&xc);
        assert_eq!(text.lines().last(), Some("EndSection"));
        assert_eq!(x11_parse(&mut text.as_bytes()), Ok(xc));
    }

    #[test]
    fn x11_file_of_somebody_else() {
        let text = "Section \"Monitor\"\nOption \"XkbLayout\" \"xx\"\nEndSection\n# comment\nSection  'InputClass'\n\
                    Option \"XkbLayout\" \"gb\"\n Option \"XkbVariant\" \"\"\nOption \"Other\" \"x\"\nEndSection\n\
                    Option \"XkbModel\" \"late\"\n";
        let xc = X11Context {
            layout: s("gb"),
            ..Default::default()
        };
        assert_eq!(x11_parse(&mut text.as_bytes()), Ok(xc));
    }

    /// From upstream's test-localed-util.c, the rest of which is in sd-basic with the functions.
    #[test]
    fn x11_context_of_an_existing_layout() {
        let mut xc = X11Context {
            layout: s("gb"),
            model: None,
            variant: s(""),
            options: s(""),
        };
        x11_context_empty_to_null(&mut xc);
        assert_eq!(
            xc,
            X11Context {
                layout: s("gb"),
                ..Default::default()
            }
        );
        assert!(x11_context_is_safe(&xc));
        assert_eq!(x11_context_verify(&xc), Ok(()));
    }
}
