//! `src/basic/dlopen-note.h`, `src/shared/dlopen-note.h` and `src/systemd/sd-dlopen.h`: notes in the ELF section .note.dlopen
//! that tell packagers, and `systemd-analyze dlopen-metadata`, which libraries a file loads at run time.

/// `SD_ELF_NOTE_DLOPEN_ANCHORED()`, to be put into the function that loads the library: the note is kept or dropped by the linker
/// together with it. `dlsym_table!` does this itself.
///
/// ```ignore
/// dlopen_note!("libmount.so.1", suggested);
/// ```
///
/// The library is named by its first soname, and has to be known here.
#[macro_export]
macro_rules! dlopen_note {
    ($soname:tt, $priority:ident) => {
        $crate::__dlopen_library! { anchored $priority $soname }
    };
}

/// `SD_ELF_NOTE_DLOPEN()` in the root of a program: how much it needs the libraries that the code it shares with others loads,
/// which only says `suggested`. The linker always keeps these.
///
/// ```ignore
/// dlopen_notes! { required: "libmount.so.1"; suggested: "libcrypto.so.4", "libpcre2-8.so.0"; }
/// ```
#[macro_export]
macro_rules! dlopen_notes {
    ($($priority:ident: $($soname:tt),+;)+) => {
        $($($crate::__dlopen_library! { plain $priority $soname })+)+
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __dlopen_library {
    ($kind:ident $p:ident "libarchive.so.13") => {
        $crate::__dlopen_emit! { $kind archive $p "archive" "Support for decompressing archive files" "libarchive.so.13" }
    };
    ($kind:ident $p:ident "libblkid.so.1") => {
        $crate::__dlopen_emit! { $kind blkid $p "blkid" "Support for block device identification" "libblkid.so.1" }
    };
    ($kind:ident $p:ident "libbz2.so.1") => {
        $crate::__dlopen_emit! { $kind bzip2 $p "bzip2" "Support bzip2 compression and decompression" "libbz2.so.1" }
    };
    ($kind:ident $p:ident "libapparmor.so.1") => {
        $crate::__dlopen_emit! { $kind apparmor $p "apparmor" "Support for AppArmor policies" "libapparmor.so.1" }
    };
    ($kind:ident $p:ident "libcrypt.so.2") => {
        $crate::__dlopen_emit! { $kind crypt $p "crypt" "Support for hashing passwords"
            "libcrypt.so.2", "libcrypt.so.1", "libcrypt.so.1.1" }
    };
    ($kind:ident $p:ident "libcrypto.so.4") => {
        $crate::__dlopen_emit! { $kind libcrypto $p "libcrypto" "Support for cryptographic operations"
            "libcrypto.so.4", "libcrypto.so.3" }
    };
    ($kind:ident $p:ident "libcryptsetup.so.12") => {
        $crate::__dlopen_emit! { $kind cryptsetup $p "cryptsetup"
            "Support for disk encryption, integrity, and authentication" "libcryptsetup.so.12" }
    };
    ($kind:ident $p:ident "libcurl.so.4") => {
        $crate::__dlopen_emit! { $kind curl $p "curl" "Support for downloading and uploading files over HTTP" "libcurl.so.4" }
    };
    ($kind:ident $p:ident "libdw.so.1") => {
        $crate::__dlopen_emit! { $kind dw $p "dw"
            "Support for backtrace and ELF package metadata decoding from core files" "libdw.so.1" }
    };
    ($kind:ident $p:ident "libelf.so.1") => {
        $crate::__dlopen_emit! { $kind elf $p "elf"
            "Support for backtraces and reading ELF package metadata from core files" "libelf.so.1" }
    };
    ($kind:ident $p:ident "libfdisk.so.1") => {
        $crate::__dlopen_emit! { $kind fdisk $p "fdisk" "Support for reading and writing partition tables" "libfdisk.so.1" }
    };
    ($kind:ident $p:ident "libfido2.so.1") => {
        $crate::__dlopen_emit! { $kind fido2 $p "fido2" "Support fido2 for encryption and authentication" "libfido2.so.1" }
    };
    ($kind:ident $p:ident "libidn2.so.0") => {
        $crate::__dlopen_emit! { $kind idn $p "idn" "Support for internationalized domain names" "libidn2.so.0" }
    };
    ($kind:ident $p:ident "liblz4.so.1") => {
        $crate::__dlopen_emit! { $kind lz4 $p "lz4" "Support lz4 compression in journal and coredump files" "liblz4.so.1" }
    };
    ($kind:ident $p:ident "liblzma.so.5") => {
        $crate::__dlopen_emit! { $kind lzma $p "lzma" "Support lzma compression in journal and coredump files" "liblzma.so.5" }
    };
    ($kind:ident $p:ident "libmount.so.1") => {
        $crate::__dlopen_emit! { $kind mount $p "mount" "Support for mount enumeration" "libmount.so.1" }
    };
    ($kind:ident $p:ident "libp11-kit.so.0") => {
        $crate::__dlopen_emit! { $kind p11kit $p "p11-kit" "Support for PKCS11 hardware tokens" "libp11-kit.so.0" }
    };
    ($kind:ident $p:ident "libpam.so.0") => {
        $crate::__dlopen_emit! { $kind pam $p "pam" "Support for LinuxPAM" "libpam.so.0" }
    };
    ($kind:ident $p:ident "libpcre2-8.so.0") => {
        $crate::__dlopen_emit! { $kind pcre2 $p "pcre2" "Support for regular expressions" "libpcre2-8.so.0" }
    };
    ($kind:ident $p:ident "libpwquality.so.1") => {
        $crate::__dlopen_emit! { $kind pwquality $p "pwquality" "Support for password quality checks" "libpwquality.so.1" }
    };
    ($kind:ident $p:ident "libselinux.so.1") => {
        $crate::__dlopen_emit! { $kind selinux $p "selinux" "Support for SELinux" "libselinux.so.1" }
    };
    ($kind:ident $p:ident "libssl.so.4") => {
        $crate::__dlopen_emit! { $kind libssl $p "libssl" "Support for TLS" "libssl.so.4", "libssl.so.3" }
    };
    ($kind:ident $p:ident "libxkbcommon.so.0") => {
        $crate::__dlopen_emit! { $kind xkbcommon $p "xkbcommon" "Support for keyboard locale descriptions" "libxkbcommon.so.0" }
    };
    ($kind:ident $p:ident "libz.so.1") => {
        $crate::__dlopen_emit! { $kind zlib $p "zlib" "Support gzip compression and decompression" "libz.so.1" }
    };
    ($kind:ident $p:ident "libzstd.so.1") => {
        $crate::__dlopen_emit! { $kind zstd $p "zstd" "Support zstd compression in journal and coredump files" "libzstd.so.1" }
    };
    ($kind:ident $p:ident $soname:tt) => {
        compile_error!(concat!("describe ", stringify!($soname), " in sd_basic::dlopen_note, for its ELF note"))
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __dlopen_priority {
    (required) => {
        "required"
    };
    (recommended) => {
        "recommended"
    };
    (suggested) => {
        "suggested"
    };
}

/// Whether this build uses the library. What loads it is compiled in any case.
#[doc(hidden)]
#[macro_export]
macro_rules! __dlopen_enabled {
    (apparmor) => {
        $crate::config::HAVE_APPARMOR as i32
    };
    (selinux) => {
        $crate::config::HAVE_SELINUX as i32
    };
    ($tag:ident) => {
        1
    };
}

/// The note itself, whose type is SD_ELF_NOTE_DLOPEN_TYPE and whose name is that of the vendor, FDO.
#[doc(hidden)]
#[macro_export]
macro_rules! __dlopen_payload {
    ($p:ident $feature:literal $description:literal $first:literal $($soname:literal)*) => {
        concat!(
            ".balign 4\n",
            ".long 884f - 883f\n",
            ".long 882f - 881f\n",
            ".long 0x407c0c0a\n",
            "883: .asciz \"FDO\"\n",
            "884: .balign 4\n",
            "881: .asciz \"[{{\\\"feature\\\":\\\"", $feature,
            "\\\",\\\"description\\\":\\\"", $description,
            "\\\",\\\"priority\\\":\\\"", $crate::__dlopen_priority!($p),
            "\\\",\\\"soname\\\":[\\\"", $first, "\\\"" $(, ",\\\"", $soname, "\\\"")*, "]}}]\"\n",
            "882: .balign 4\n",
        )
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __dlopen_emit {
    // Of several equal ones the assembler and the linker keep one. The reference to the anchor is what ties the note to the function.
    (anchored $tag:ident $p:ident $feature:literal $description:literal $($soname:literal),+) => {{
        unsafe extern "C" {
            #[link_name = concat!("__sd_dlopen_anchor_", stringify!($tag), "_", $crate::__dlopen_priority!($p))]
            static ANCHOR: u8;
        }
        // SAFETY: there is no instruction in it, only data in sections of their own.
        unsafe {
            std::arch::asm!(
                concat!(".ifndef \"sd_dlopen:emitted:", stringify!($tag), "_", stringify!($p), "\""),
                concat!(".equ \"sd_dlopen:emitted:", stringify!($tag), "_", stringify!($p), "\", 1"),
                concat!(".pushsection .data.sd_dlopen_dummy.", stringify!($tag), "_", stringify!($p),
                    ", \"awG\", %progbits, sd_dlopen_group_", stringify!($tag), "_", stringify!($p), ", comdat"),
                concat!(".weak __sd_dlopen_anchor_", stringify!($tag), "_", stringify!($p)),
                concat!(".hidden __sd_dlopen_anchor_", stringify!($tag), "_", stringify!($p)),
                concat!(".type __sd_dlopen_anchor_", stringify!($tag), "_", stringify!($p), ", %object"),
                ".balign 8",
                // A label would be refused, since inlining might repeat it. .ifndef takes care of that.
                concat!(".set __sd_dlopen_anchor_", stringify!($tag), "_", stringify!($p), ", ."),
                ".byte 0",
                ".popsection",
                ".if {enabled}",
                concat!(".pushsection .note.dlopen, \"aGo\", %note, __sd_dlopen_anchor_", stringify!($tag), "_", stringify!($p),
                    ", sd_dlopen_group_", stringify!($tag), "_", stringify!($p), ", comdat"),
                $crate::__dlopen_payload!($p $feature $description $($soname)+),
                ".popsection",
                ".endif",
                ".endif",
                "/* {0} */",
                in(reg) &raw const ANCHOR,
                enabled = const $crate::__dlopen_enabled!($tag),
                options(readonly, nostack, preserves_flags),
            );
        }
    }};
    (plain $tag:ident $p:ident $feature:literal $description:literal $($soname:literal),+) => {
        std::arch::global_asm!(
            ".if {enabled}",
            ".pushsection .note.dlopen, \"aR\", %note",
            $crate::__dlopen_payload!($p $feature $description $($soname)+),
            ".popsection",
            ".endif",
            enabled = const $crate::__dlopen_enabled!($tag),
        );
    };
}

#[cfg(test)]
mod tests {
    #[test]
    fn notes_of_this_program() {
        crate::dlopen_note!("libmount.so.1", suggested);
        crate::dlopen_note!("libmount.so.1", suggested);
        crate::dlopen_note!("libcrypto.so.4", recommended);
        let program = std::fs::read("/proc/self/exe").unwrap();
        let notes = |json: &[u8]| {
            let mut note = b"\x0a\x0c\x7c\x40FDO\0".to_vec();
            note.extend(json);
            note.push(0);
            program.windows(note.len()).filter(|w| **w == note).count()
        };
        let mount = br#"[{"feature":"mount","description":"Support for mount enumeration","priority":"suggested","soname":["libmount.so.1"]}]"#;
        let crypto = br#"[{"feature":"libcrypto","description":"Support for cryptographic operations","priority":"recommended","soname":["libcrypto.so.4","libcrypto.so.3"]}]"#;
        assert_eq!((notes(mount), notes(crypto)), (1, 1));
    }
}
