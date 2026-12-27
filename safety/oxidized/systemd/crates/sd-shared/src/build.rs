//! `src/basic/build.c`: what `--version` prints.

use crate::ansi_color::{ansi_highlight, ansi_normal, colors_enabled};

pub const PROJECT_VERSION: u32 = 262;
pub const PROJECT_VERSION_FULL: &str = "262.2";

/// What the suite as a whole is built with.
pub const SYSTEMD_FEATURES: &str = "+PAM +AUDIT -SELINUX -APPARMOR +IMA +IPE +SMACK +SECCOMP +GNUTLS +OPENSSL \
+ACL +BLKID +CURL +ELFUTILS +FIDO2 +IDN2 +KMOD +LIBCRYPTSETUP +LIBCRYPTSETUP_PLUGINS +LIBFDISK +PCRE2 +PWQUALITY \
+P11KIT +QRENCODE +TPM2 +BZIP2 +LZ4 +XZ +ZLIB +ZSTD +BPF_FRAMEWORK +BTF +XKBCOMMON +UTMP +LIBARCHIVE";

fn systemd_features_with_color() -> String {
    let word = |w: &str| match w.as_bytes()[0] {
        b'+' => format!("\x1B[0;1;32m+\x1B[0;32m{}\x1B[0m", &w[1..]),
        b'-' => format!("\x1B[0;1;31m-\x1B[0;31m{}\x1B[0m", &w[1..]),
        _ => w.to_string(),
    };
    SYSTEMD_FEATURES
        .split(' ')
        .map(word)
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn version() {
    let features = if colors_enabled() {
        systemd_features_with_color()
    } else {
        SYSTEMD_FEATURES.to_string()
    };
    println!(
        "{}systemd {PROJECT_VERSION}{} ({PROJECT_VERSION_FULL})\n{features}",
        ansi_highlight(),
        ansi_normal()
    );
}

/// Used by udev, where dracut relies on a single integer.
pub fn version_only() {
    println!("{PROJECT_VERSION}");
}
