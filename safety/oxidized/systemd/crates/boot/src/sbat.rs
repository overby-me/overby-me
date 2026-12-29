//! `src/fundamental/sbat.h` and the sections that tell what a program is. The programs put them into place with [`section!`].

use crate::config::*;

#[doc(hidden)]
pub const fn text_len(parts: &[&str]) -> usize {
    let (mut n, mut i) = (0, 0);
    while i < parts.len() {
        n += parts[i].len();
        i += 1;
    }
    n
}

/// The parts one after the other, and zeros for the rest of the array.
#[doc(hidden)]
pub const fn text<const N: usize>(parts: &[&str]) -> [u8; N] {
    let mut bytes = [0; N];
    let (mut n, mut p) = (0, 0);
    while p < parts.len() {
        let (s, mut i) = (parts[p].as_bytes(), 0);
        while i < s.len() {
            bytes[n] = s[i];
            n += 1;
            i += 1;
        }
        p += 1;
    }
    bytes
}

/// `DECLARE_NOALLOC_SECTION()`: a section of the program with this text, or without contents nothing.
#[macro_export]
macro_rules! section {
    ($name:literal, $parts:expr) => {
        const _: () = {
            const N: usize = $crate::sbat::text_len($parts);
            #[used]
            #[unsafe(link_section = $name)]
            static TEXT: [u8; N] = $crate::sbat::text($parts);
        };
    };
    ($name:literal, $parts:expr, padded) => {
        const _: () = {
            // Room for whoever wants to add lines later: up to the next 512 bytes, and 512 more.
            const N: usize = $crate::sbat::padded($crate::sbat::text_len($parts));
            #[used]
            #[unsafe(link_section = $name)]
            static TEXT: [u8; N] = $crate::sbat::text($parts);
        };
    };
}

#[doc(hidden)]
pub const fn padded(n: usize) -> usize {
    assert!(n <= 512, "the text does not fit");
    if n == 0 {
        0
    } else {
        n.next_multiple_of(512) + 512
    }
}

const fn sbat(component: &'static str) -> [&'static str; 23] {
    if SBAT_DISTRO.is_empty() {
        return [""; 23];
    }
    [
        "sbat,1,SBAT Version,sbat,1,https://github.com/rhboot/shim/blob/main/SBAT.md\n",
        "systemd-",
        component,
        ",1,The systemd Developers,systemd,",
        PROJECT_VERSION,
        ",",
        PROJECT_URL,
        "\n",
        "systemd-",
        component,
        ".",
        SBAT_DISTRO,
        ",",
        SBAT_DISTRO_GENERATION,
        ",",
        SBAT_DISTRO_SUMMARY,
        ",",
        SBAT_DISTRO_PKGNAME,
        ",",
        SBAT_DISTRO_VERSION,
        ",",
        SBAT_DISTRO_URL,
        "\n",
    ]
}

pub const SBAT_BOOT_SECTION_TEXT: &[&str] = &sbat("boot");
pub const SBAT_STUB_SECTION_TEXT: &[&str] = &sbat("stub");

/// What `.sdmagic` says about systemd-boot, which looks for this in the default loader, to not offer itself.
pub const SD_MAGIC_PARTS: &[&str] = &["#### LoaderInfo: systemd-boot ", GIT_VERSION, " ####"];
pub const SD_MAGIC: [u8; text_len(SD_MAGIC_PARTS)] = text(SD_MAGIC_PARTS);
