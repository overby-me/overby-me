//! What this version is, and what the suite as a whole is built with.

use crate::config::{HAVE_APPARMOR, HAVE_SELINUX};

pub const PROJECT_VERSION: u32 = 262;
pub const PROJECT_VERSION_FULL: &str = "262.2";
/// Upstream's `GIT_VERSION`.
pub const GIT_VERSION: &str = "262.2";

pub const SYSTEMD_FEATURES: &str = crate::const_concat!(
    "+PAM +AUDIT ",
    if HAVE_SELINUX { "+" } else { "-" },
    "SELINUX ",
    if HAVE_APPARMOR { "+" } else { "-" },
    "APPARMOR +IMA +IPE +SMACK +SECCOMP +GNUTLS +OPENSSL \
+ACL +BLKID +CURL +ELFUTILS +FIDO2 +IDN2 +KMOD +LIBCRYPTSETUP +LIBCRYPTSETUP_PLUGINS +LIBFDISK +PCRE2 +PWQUALITY \
+P11KIT +QRENCODE +TPM2 +BZIP2 +LZ4 +XZ +ZLIB +ZSTD +BPF_FRAMEWORK +BTF +XKBCOMMON +UTMP +LIBARCHIVE"
);
