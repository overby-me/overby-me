//! `efi-config.h`: what upstream's build derives from the options of meson. An option such as -Dsbat-distro= is the environment variable
//! `$SYSTEMD_OPTION_SBAT_DISTRO` while cargo builds this crate.

use crate::proto::simple_text_io::*;

macro_rules! option {
    ($name:literal, $default:expr) => {
        match option_env!(concat!("SYSTEMD_OPTION_", $name)) {
            Some(value) => value,
            None => $default,
        }
    };
}

pub const PROJECT_VERSION: &str = "262";
pub const GIT_VERSION: &str = "262.2";
pub const PROJECT_URL: &str = "https://systemd.io/";

#[cfg(target_arch = "x86_64")]
pub const EFI_MACHINE_TYPE_NAME: &str = "x64";
#[cfg(target_arch = "aarch64")]
pub const EFI_MACHINE_TYPE_NAME: &str = "aa64";

pub const ENABLE_TPM: bool = matches!(option!("TPM", "true").as_bytes(), b"true");

/// Without it there is no `.sbat`. What upstream's default, `auto`, stands for is found out by `tools/build-efi.nu`.
pub const SBAT_DISTRO: &str = option!("SBAT_DISTRO", "");
pub const SBAT_DISTRO_GENERATION: &str = option!("SBAT_DISTRO_GENERATION", "1");
pub const SBAT_DISTRO_SUMMARY: &str = option!("SBAT_DISTRO_SUMMARY", "");
pub const SBAT_DISTRO_PKGNAME: &str = option!("SBAT_DISTRO_PKGNAME", "systemd");
pub const SBAT_DISTRO_VERSION: &str = option!("SBAT_DISTRO_VERSION", GIT_VERSION);
pub const SBAT_DISTRO_URL: &str = option!("SBAT_DISTRO_URL", "");

pub const COLOR_NORMAL: usize = color(option!("EFI_COLOR_NORMAL", "lightgray,black"));
pub const COLOR_ENTRY: usize = color(option!("EFI_COLOR_ENTRY", "lightgray,black"));
pub const COLOR_HIGHLIGHT: usize = color(option!("EFI_COLOR_HIGHLIGHT", "black,lightgray"));
pub const COLOR_EDIT: usize = color(option!("EFI_COLOR_EDIT", "black,lightgray"));

/// "foreground,background"
#[expect(clippy::panic, reason = "it stops the compiler, never a program")]
const fn color(option: &str) -> usize {
    let s = option.as_bytes();
    let mut i = 0;
    while i < s.len() {
        if s[i] == b',' {
            let (fg, bg) = s.split_at(i);
            let Some((_, bg)) = bg.split_first() else {
                break;
            };
            return EFI_TEXT_ATTR(color_from_name(fg), color_from_name(bg));
        }
        i += 1;
    }
    panic!("a color is not of the form foreground,background")
}

#[expect(clippy::panic, reason = "it stops the compiler, never a program")]
const fn color_from_name(name: &[u8]) -> usize {
    match name.trim_ascii() {
        b"black" => EFI_BLACK,
        b"blue" => EFI_BLUE,
        b"green" => EFI_GREEN,
        b"cyan" => EFI_CYAN,
        b"red" => EFI_RED,
        b"magenta" => EFI_MAGENTA,
        b"brown" => EFI_BROWN,
        b"lightgray" => EFI_LIGHTGRAY,
        b"bright" => EFI_BRIGHT,
        b"darkgray" => EFI_DARKGRAY,
        b"lightblue" => EFI_LIGHTBLUE,
        b"lightgreen" => EFI_LIGHTGREEN,
        b"lightcyan" => EFI_LIGHTCYAN,
        b"lightred" => EFI_LIGHTRED,
        b"lightmagenta" => EFI_LIGHTMAGENTA,
        b"yellow" => EFI_YELLOW,
        b"white" => EFI_WHITE,
        _ => panic!("no such color"),
    }
}

const _: () = assert!(
    SBAT_DISTRO.is_empty() || !(SBAT_DISTRO_SUMMARY.is_empty() || SBAT_DISTRO_URL.is_empty()),
    "$SYSTEMD_OPTION_SBAT_DISTRO needs a summary and a URL"
);
