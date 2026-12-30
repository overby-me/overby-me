//! `config.h`: what upstream's build derives from the options of meson. An option such as -Dmount-path= is the environment variable
//! `$SYSTEMD_OPTION_MOUNT_PATH` while cargo builds this crate, and has upstream's default without it.
//!
//! Only what upstream takes from there belongs here. Where C has a plain "/usr/lib/...", so do we.

macro_rules! option {
    ($name:literal, $default:expr) => {
        match option_env!(concat!("SYSTEMD_OPTION_", $name)) {
            Some(value) => value,
            None => $default,
        }
    };
}

#[doc(hidden)]
pub const fn concat_len(parts: &[&str]) -> usize {
    let mut len = 0;
    let mut i = 0;
    while i < parts.len() {
        len += parts[i].len();
        i += 1;
    }
    len
}

#[doc(hidden)]
pub const fn concat_bytes<const N: usize>(parts: &[&str]) -> [u8; N] {
    let mut bytes = [0; N];
    let mut at = 0;
    let mut i = 0;
    while i < parts.len() {
        let part = parts[i].as_bytes();
        let mut j = 0;
        while j < part.len() {
            bytes[at] = part[j];
            at += 1;
            j += 1;
        }
        i += 1;
    }
    bytes
}

/// C's `PREFIX "/lib"`: `concat!()` for constants, which gives a `&'static str`.
#[macro_export]
macro_rules! const_concat {
    ($($part:expr),+ $(,)?) => {{
        const PARTS: &[&str] = &[$($part),+];
        const BYTES: [u8; $crate::config::concat_len(PARTS)] = $crate::config::concat_bytes(PARTS);
        match ::core::str::from_utf8(&BYTES) {
            Ok(s) => s,
            Err(_) => panic!("not UTF-8"),
        }
    }};
}

/// The same as a `&'static CStr`.
#[macro_export]
macro_rules! const_cstr {
    ($($part:expr),+ $(,)?) => {
        const {
            match ::core::ffi::CStr::from_bytes_with_nul($crate::const_concat!($($part),+, "\0").as_bytes()) {
                Ok(s) => s,
                Err(_) => panic!("a NUL byte in a constant"),
            }
        }
    };
}

#[expect(clippy::panic, reason = "it stops the compiler, never a program")]
const fn parse_u32(s: &str) -> u32 {
    match u32::from_str_radix(s, 10) {
        Ok(v) => v,
        Err(_) => panic!("an option is not a number"),
    }
}

#[expect(clippy::panic, reason = "it stops the compiler, never a program")]
const fn parse_bool(s: &str) -> bool {
    match s.as_bytes() {
        b"true" => true,
        b"false" => false,
        _ => panic!("an option is neither true nor false"),
    }
}

#[expect(clippy::panic, reason = "it stops the compiler, never a program")]
const fn parse_pam_modules(s: &str) -> bool {
    match s.as_bytes() {
        b"library" => false,
        b"rust" => true,
        _ => panic!("$SYSTEMD_OPTION_PAM_MODULES is neither library nor rust"),
    }
}

#[expect(clippy::panic, reason = "it stops the compiler, never a program")]
const fn parse_drivers(s: &str) -> bool {
    match s.as_bytes() {
        b"library" => false,
        b"process" => true,
        _ => panic!("$SYSTEMD_OPTION_DRIVERS is neither library nor process"),
    }
}

/// Without a slash at the end.
pub const PREFIX: &str = option!("PREFIX", "/usr");
/// Upstream supports nothing else. With another one its directories are searched in addition to those below /usr.
pub const PREFIX_IS_USR: bool = matches!(PREFIX.as_bytes(), b"/usr");
pub const BINDIR: &str = const_concat!(PREFIX, "/bin");
pub const LIBDIR: &str = const_concat!(PREFIX, "/lib");
pub const LIBEXECDIR: &str = const_concat!(PREFIX, "/lib/systemd");
/// `pkgdatadir` of upstream's build.
pub const PKGDATADIR: &str = const_concat!(PREFIX, "/share/systemd");
pub const UDEVLIBEXECDIR: &str = const_concat!(PREFIX, "/lib/udev");
pub const BOOTLIBDIR: &str = const_concat!(LIBEXECDIR, "/boot/efi");
pub const DOCUMENT_ROOT: &str = const_concat!(PKGDATADIR, "/gatewayd");
pub const SYSTEM_DATA_UNIT_DIR: &str = const_concat!(LIBEXECDIR, "/system");
pub const SYSTEM_ENV_GENERATOR_DIR: &str =
    const_concat!(LIBEXECDIR, "/system-environment-generators");
pub const SYSTEM_GENERATOR_DIR: &str = const_concat!(LIBEXECDIR, "/system-generators");
pub const USER_DATA_UNIT_DIR: &str = const_concat!(LIBEXECDIR, "/user");
pub const USER_ENV_GENERATOR_DIR: &str = const_concat!(LIBEXECDIR, "/user-environment-generators");
pub const USER_GENERATOR_DIR: &str = const_concat!(LIBEXECDIR, "/user-generators");
pub const VARLINK_BRIDGES_DIR: &str = const_concat!(LIBEXECDIR, "/varlink-bridges");
pub const VENDOR_KEYRING_PATH: &str = const_concat!(LIBEXECDIR, "/import-pubring.pgp");
pub const SYSTEMD_KBD_MODEL_MAP: &str = const_concat!(PKGDATADIR, "/kbd-model-map");
pub const SYSTEMD_LANGUAGE_FALLBACK_MAP: &str = const_concat!(PKGDATADIR, "/language-fallback-map");

pub const SYSTEMD_CATALOG_DIR: &str = const_concat!(LIBEXECDIR, "/catalog");
pub const SYSTEMD_CLONESETUP_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-clonesetup");
pub const SYSTEMD_CRYPTSETUP_PATH: &str = const_concat!(BINDIR, "/systemd-cryptsetup");
pub const SYSTEMD_DRIVER_HOST_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-driver-host");
pub const SYSTEMD_EXECUTOR_BINARY_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-executor");
pub const SYSTEMD_EXPORT_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-export");
pub const SYSTEMD_FSCK_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-fsck");
pub const SYSTEMD_HOMEWORK_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-homework");
pub const SYSTEMD_IMPORT_FS_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-import-fs");
pub const SYSTEMD_IMPORT_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-import");
pub const SYSTEMD_INTEGRITYSETUP_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-integritysetup");
pub const SYSTEMD_MAKEFS_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-makefs");
pub const SYSTEMD_MOUNTWORK_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-mountwork");
pub const SYSTEMD_NSRESOURCEWORK_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-nsresourcework");
pub const SYSTEMD_PULL_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-pull");
pub const SYSTEMD_SHUTDOWN_BINARY_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-shutdown");
pub const SYSTEMD_SYSUPDATE_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-sysupdate");
pub const SYSTEMD_TTY_ASK_PASSWORD_AGENT_BINARY_PATH: &str =
    const_concat!(BINDIR, "/systemd-tty-ask-password-agent");
pub const SYSTEMD_USERWORK_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-userwork");
pub const SYSTEMD_VERITYSETUP_PATH: &str = const_concat!(LIBEXECDIR, "/systemd-veritysetup");

pub const KBD_LOADKEYS: &str = option!("LOADKEYS_PATH", "/usr/bin/loadkeys");
pub const KBD_SETFONT: &str = option!("SETFONT_PATH", "/usr/bin/setfont");
pub const KEXEC: &str = option!("KEXEC_PATH", "/usr/bin/kexec");
pub const MOUNT_PATH: &str = option!("MOUNT_PATH", "/usr/bin/mount");
/// Where libcryptsetup has its token plugins. If this is empty, the dynamic linker looks for them. Only `sd-luks` wants to know,
/// libcryptsetup has it compiled in.
pub const CRYPTSETUP_TOKEN_PATH: &str = option!("CRYPTSETUP_TOKEN_PATH", "/usr/lib/cryptsetup");
pub const NOLOGIN: &str = option!("NOLOGIN_PATH", "/usr/bin/nologin");
pub const QUOTACHECK: &str = option!("QUOTACHECK_PATH", "/usr/bin/quotacheck");
pub const SULOGIN: &str = option!("SULOGIN_PATH", "/usr/bin/sulogin");
pub const SWAPOFF: &str = option!("SWAPOFF_PATH", "/usr/bin/swapoff");
pub const SWAPON: &str = option!("SWAPON_PATH", "/usr/bin/swapon");
pub const UMOUNT_PATH: &str = option!("UMOUNT_PATH", "/usr/bin/umount");

pub const DEFAULT_USER_SHELL: &str = option!("DEFAULT_USER_SHELL", "/bin/bash");
pub const NTP_SERVERS: &str = option!(
    "NTP_SERVERS",
    "time1.google.com time2.google.com time3.google.com time4.google.com"
);
pub const DNS_SERVERS: &str = option!(
    "DNS_SERVERS",
    "1.1.1.1#one.one.one.one 8.8.8.8#dns.google 9.9.9.9#dns.quad9.net \
    1.0.0.1#one.one.one.one 8.8.4.4#dns.google 149.112.112.112#dns.quad9.net \
    2606:4700:4700::1111#one.one.one.one 2001:4860:4860::8888#dns.google 2620:fe::fe#dns.quad9.net \
    2606:4700:4700::1001#one.one.one.one 2001:4860:4860::8844#dns.google 2620:fe::9#dns.quad9.net"
);
pub const DEFAULT_DNSSEC: &str = option!("DEFAULT_DNSSEC", "allow-downgrade");
pub const DEFAULT_LLMNR: &str = option!("DEFAULT_LLMNR", "yes");
pub const DEFAULT_MDNS: &str = option!("DEFAULT_MDNS", "yes");
pub const DEFAULT_TIMEOUT_SEC: u32 = parse_u32(option!("DEFAULT_TIMEOUT_SEC", "90"));
pub const DEFAULT_USER_TIMEOUT_SEC: u32 = parse_u32(option!("DEFAULT_USER_TIMEOUT_SEC", "90"));
pub const UPDATE_HELPER_USER_TIMEOUT_SEC: u32 =
    parse_u32(option!("UPDATE_HELPER_USER_TIMEOUT_SEC", "15"));
pub const DEFAULT_KILL_USER_PROCESSES: bool =
    parse_bool(option!("DEFAULT_KILL_USER_PROCESSES", "true"));
pub const FIRST_BOOT_FULL_PRESET: bool = parse_bool(option!("FIRST_BOOT_FULL_PRESET", "false"));
/// Without this and without the directory /var/log/journal nothing would survive a restart.
pub const JOURNAL_STORAGE_DEFAULT: &str = option!("JOURNAL_STORAGE_DEFAULT", "persistent");
pub const STATUS_UNIT_FORMAT_DEFAULT: &str = option!("STATUS_UNIT_FORMAT_DEFAULT", "description");
/// Whether /etc/login.defs decides which IDs belong to the system.
pub const COMPAT_MUTABLE_UID_BOUNDARIES: bool =
    parse_bool(option!("COMPAT_MUTABLE_UID_BOUNDARIES", "false"));
/// Whether /usr/sbin and /usr/bin may be two directories.
pub const SPLIT_BIN: bool = parse_bool(option!("SPLIT_BIN", "false"));
/// Where packages describe their modules for PKCS#11, `module_config` of p11-kit's build.
pub const P11_MODULE_CONFIGS: &str = option!("P11_MODULE_CONFIGS", "/usr/share/p11-kit/modules");
/// Where these modules are if they are described without a path, `module_path` of its build. If empty, it is searched below /usr.
pub const P11_MODULE_PATH: &str = option!("P11_MODULE_PATH", "");
pub const TTY_GID_STR: &str = option!("TTY_GID", "5");
pub const TTY_GID: libc::gid_t = parse_u32(TTY_GID_STR);

/// Where libpam takes modules from that have no path.
pub const PAM_MODULE_DIR: &str = option!("PAM_MODULE_DIR", const_concat!(LIBDIR, "/security"));
/// Where it looks for `pam.d`, apart from /etc and /usr/lib.
pub const PAM_VENDORDIR: &str = option!("PAM_VENDORDIR", "");
/// Not without a dynamic linker, see docs/ARCHITECTURE.md.
pub const CAN_LOAD_LIBRARIES: bool = !cfg!(libc_in_rust);

/// Where its modules have their configuration, `sconfigdir` of its build.
pub const PAM_SCONFIGDIR: &str = option!("PAM_SCONFIGDIR", "/etc/security");
/// Whether modules in Rust that are linked into systemd-executor stand in for some of its modules. The others are always loaded.
pub const PAM_MODULES_IN_RUST: bool = parse_pam_modules(option!("PAM_MODULES", "library"));

/// Whether libselinux is used, where it is there. Off unless asked for, like in the build that ours is compared with.
pub const HAVE_SELINUX: bool = parse_bool(option!("SELINUX", "false"));
/// The same for libapparmor.
pub const HAVE_APPARMOR: bool = parse_bool(option!("APPARMOR", "false"));
/// Whether libcryptsetup is used, where it is there. With "rust" for this option it is `sd-luks` instead, see `sd_shared::cryptsetup_util`.
pub const HAVE_LIBCRYPTSETUP: bool = match option!("CRYPTSETUP", "library").as_bytes() {
    b"library" => true,
    b"rust" => false,
    _ => panic!("$SYSTEMD_OPTION_CRYPTSETUP is neither library nor rust"),
};
// `sd-luks` is under the GPL, so cargo must not even compile it otherwise.
const _: () = assert!(
    HAVE_LIBCRYPTSETUP != cfg!(cryptsetup_in_rust),
    "$SYSTEMD_OPTION_CRYPTSETUP=rust and RUSTFLAGS='--cfg cryptsetup_in_rust' go together"
);

/// Whether drivers in C by others, for PKCS#11 and the TPM, are loaded by systemd-driver-host instead of the program that needs them:
/// `$SYSTEMD_OPTION_DRIVERS` is `process` or `library`. `sd-pkcs11` and `sd-tpm2` have a cfg for it.
pub const DRIVERS_IN_HOST: bool = parse_drivers(option!("DRIVERS", "library"));

/// Whether crates in pure Rust do the cryptography, and not libcrypto and libssl: `$SYSTEMD_OPTION_CRYPTO` is `rust` or `library`.
pub const CRYPTO_IN_RUST: bool = match option!("CRYPTO", "library").as_bytes() {
    b"library" => false,
    b"rust" => true,
    _ => panic!("$SYSTEMD_OPTION_CRYPTO is neither library nor rust"),
};
// Only a cfg can keep cargo from compiling the crates of the other way.
const _: () = assert!(
    CRYPTO_IN_RUST == cfg!(crypto_in_rust),
    "$SYSTEMD_OPTION_CRYPTO=rust and RUSTFLAGS='--cfg crypto_in_rust' go together"
);

// The rest are not options of upstream's build. nixpkgs sets them with patches and compiler flags, since NixOS has no /usr.

/// The generation of the system that is active, which daemon-reexec and switch-root have to change to.
pub const SYSTEMD_BINARY_PATH: &str =
    option!("SYSTEMD_BINARY_PATH", const_concat!(LIBEXECDIR, "/systemd"));
pub const SYSTEM_SHUTDOWN_PATH: &str = option!(
    "SYSTEM_SHUTDOWN_PATH",
    const_concat!(LIBEXECDIR, "/system-shutdown")
);
pub const SYSTEM_SLEEP_PATH: &str = option!(
    "SYSTEM_SLEEP_PATH",
    const_concat!(LIBEXECDIR, "/system-sleep")
);
/// Where commands without a path are searched for by default, instead of upstream's three variants.
pub const DEFAULT_PATH: Option<&str> = option_env!("SYSTEMD_OPTION_DEFAULT_PATH");
pub const ZONEINFO_DIR: &str = option!("ZONEINFO_DIR", "/usr/share/zoneinfo");
/// Where depmod(8) has put the modules, separated by colons. The first directory that has the running kernel counts.
pub const MODULES_DIRS: &str = option!("MODULES_DIRS", "/lib/modules");
/// Mount points that belong to the operating system as /usr does, separated by colons: neither local-fs.target nor the shutdown
/// takes them away.
pub const OS_MOUNTS: &str = option!("OS_MOUNTS", "");
/// Whether a system with /bin or /usr/sbin apart from /usr/bin is tainted.
pub const TAINT_UNMERGED_USR: bool = parse_bool(option!("TAINT_UNMERGED_USR", "true"));

/// Whether `path` is one of [`OS_MOUNTS`].
pub fn path_is_os_mount(path: &str) -> bool {
    OS_MOUNTS
        .split(':')
        .any(|m| !m.is_empty() && crate::path_util::path_equal(path, m))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_defaults() {
        if option_env!("SYSTEMD_OPTION_PREFIX").is_some() {
            return;
        }
        assert_eq!(BOOTLIBDIR, "/usr/lib/systemd/boot/efi");
        assert_eq!(SYSTEMD_CRYPTSETUP_PATH, "/usr/bin/systemd-cryptsetup");
        assert_eq!(SYSTEMD_BINARY_PATH, "/usr/lib/systemd/systemd");
        assert_eq!(TTY_GID, 5);
        assert!(!path_is_os_mount(""));
        assert!(!path_is_os_mount("/usr"));
    }
}
