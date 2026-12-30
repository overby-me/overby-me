//! LUKS1, plain volumes, and volumes that are being encrypted.

use super::{LUKS_UUID, QUICK, dump};
use crate::harness::*;

const RANDOM: &str =
    "head -c 1M /dev/urandom > random; dd if=random of=/dev/mapper/v bs=64k 2>/dev/null";

#[test]
#[ignore = "wants root in a virtual machine"]
fn luks1_open() {
    if !in_vm() {
        return;
    }
    directory();
    let mut t = Tally::default();
    sh(
        "printf passphrase > pass; printf other > other; printf wrong > wrong; truncate -s 40M disk; truncate -s 4M header",
    );
    let d = sh("losetup --show -f disk");
    let quick = QUICK.replace("--pbkdf pbkdf2 ", "");
    for options in [
        "",
        "--key-size 256",
        "--cipher aes-cbc-essiv:sha256 --key-size 256",
        "--cipher aes-cbc-essiv:sha256 --key-size 128",
        "--cipher aes-cbc-plain --key-size 256",
        "--cipher aes-xts-plain --key-size 512",
        "--cipher aes-ecb --key-size 256",
        "--cipher serpent-xts-plain64 --key-size 512",
        "--cipher twofish-cbc-essiv:sha256 --key-size 256",
        "--hash sha1",
        "--hash sha512",
        "--hash ripemd160",
        "--hash whirlpool",
        "--align-payload 8192",
        "--align-payload 1",
        "--header header",
        "--header header --align-payload 0",
    ] {
        let (separate, init) = if options.contains("--header") {
            ("--header header", format!("init_data header {d}"))
        } else {
            ("", format!("init {d}"))
        };
        let on = if separate.is_empty() {
            d.as_str()
        } else {
            "header"
        };
        sh(&format!(
            "cryptsetup {quick} --type luks1 --uuid {LUKS_UUID} {options} luksFormat {d} pass; \
             cryptsetup {quick} {separate} luksAddKey --key-slot 5 --key-file pass {d} other; \
             cryptsetup open {separate} --key-file pass {d} v; {RANDOM}; cryptsetup close v; \
             cryptsetup luksDump --batch-mode --dump-volume-key --key-file pass --volume-key-file vk {separate} {d} >/dev/null"
        ));
        let bytes = std::fs::read("vk").unwrap();
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let key = format!("hex:{hex}");
        sh("shred -u vk");
        let state = STATE.replace("sh ", "");
        let steps = format!(
            "{init}\nload -\ninfo\nslots\nflags\nkey -1 @pass\nkey 0 @pass\nkey 5 @pass\nkey 5 @other\nkey 9 @pass\nkey -1 @wrong\n\
             activate_pass v -1 @pass 0\nsh {state}; head -c 1M /dev/mapper/v | cmp - random\nresize v 100\nresize v 0\n\
             suspend v\nsh dmsetup table --showkeys v\nresume v hex:00\nresume v {key}\n\
             sh head -c 1M /dev/mapper/v | cmp - random\nactivate_pass v -1 @pass 0\n\
             drop\ninit_by_name v\ninfo\nslots\ndeactivate v 0\ndrop\n{init}\nload LUKS1\nactivate_key v {key} 1\n\
             sh dmsetup table --showkeys v; dmsetup info -c --noheadings -o readonly v\ndeactivate v 0\n\
             activate_key v hex:00 0\nactivate_key - {key} 0\nkeyring 0\nactivate_pass v 5 @other 0x18\nsh dmsetup table --showkeys v\n\
             deactivate v 0\ndrop\n{init}\nload LUKS2"
        );
        t.steps(&format!("LUKS1 {options}"), "true", &steps);
        // Nothing here changes such a header.
        t.steps(
            &format!("LUKS1 {options}, changes"),
            &format!("cp {on} before 2>/dev/null || cat {on} > before"),
            &format!("{init}\nload LUKS1\nset_flags 8\nset_token -1 {{\"type\":\"a\",\"keyslots\":[]}}\ntoken 0\nsh head -c 2M {on} | cmp -n 2097152 - before"),
        );
    }
    t.finish("luks1_open");
}

#[test]
#[ignore = "wants root in a virtual machine"]
fn plain() {
    if !in_vm() {
        return;
    }
    directory();
    let mut t = Tally::default();
    sh("truncate -s 40M disk; head -c 100 /dev/zero | tr '\\0' x > long");
    let d = sh("losetup --show -f disk");
    let volume = |what: &str| {
        format!(
            "init {d}\n{what}\ninfo\nactivate_pass v -1 passphrase 0\n{STATE}\nresize v 100\nresize v 0\nsuspend v\nactivate_pass v -1 x 0\n\
             drop\ninit_by_name v\ninfo\ndeactivate v 0"
        )
    };
    for hash in [
        "ripemd160",
        "sha1",
        "sha256",
        "sha512",
        "whirlpool",
        "md5",
        "plain",
        "foo",
        "-",
        "sha256:20",
        "sha512:99",
        "sha256:0",
        "sha256:x",
    ] {
        for size in [16, 32, 64] {
            let mode = if size == 64 {
                "xts-plain64"
            } else {
                "cbc-essiv:sha256"
            };
            let what = format!("format_plain aes {mode} {hash} {size} 0 0 512");
            t.steps(&what, "true", &volume(&what));
        }
    }
    for what in [
        "aes cbc-plain ripemd160 32 0 0 512",
        "aes xts-plain64 sha256 64 8 0 512",
        "aes xts-plain64 sha256 64 8 16 512",
        "aes xts-plain64 sha256 64 0 0 4096",
        "aes xts-plain64 sha256 64 8 8 4096",
        "aes xts-plain64 sha256 64 1 0 4096",
        "aes xts-plain64 sha256 64 0 1 4096",
        "aes xts-plain64 sha256 64 0 0 0",
        "aes xts-plain64 sha256 64 0 0 1024",
        "aes xts-plain64 sha256 64 0 0 100",
        "aes xts-plain64 sha256 64 0 0 8192",
        "aes xts-plain64 sha256 64 81920 0 512",
        "aes xts-plain64 sha256 64 81912 0 512",
        "aes xts-plain64 sha256 64 90000 0 512",
        "aes xts-plain64 sha256 0 0 0 512",
        "aes xts-plain64 sha256 2000 0 0 512",
        "aes ecb sha256 32 0 0 512",
        "serpent xts-plain64 sha256 64 0 0 512",
        "twofish cbc-plain sha256 32 0 0 512",
        "cipher_null ecb sha256 32 0 0 512",
        "cipher_null ecb - 0 0 0 512",
        "foo xts-plain64 sha256 64 0 0 512",
        "aes foo sha256 64 0 0 512",
        "capi:xts(aes) plain64 sha256 64 0 0 512",
        "capi:adiantum(xchacha20,aes) plain64 sha256 32 0 0 4096",
        "aes hctr2-plain64 sha256 32 0 0 4096",
    ] {
        let what = format!("format_plain {what}");
        t.steps(&what, "true", &volume(&what));
    }
    let xts = "format_plain aes xts-plain64 sha256 64 0 0 512";
    let key = format!("hex:{}", "0123456789abcdef".repeat(8));
    let same = format!("hex:{}", "00".repeat(64));
    for (what, steps) in [
        (
            "keys",
            format!(
                "init {d}\n{xts}\nactivate_key v {key} 0\n{STATE}\nactivate_key v {key} 0\ndeactivate v 0\nactivate_key v {key} 1\nsh dmsetup table --showkeys v; dmsetup info -c --noheadings -o readonly v\ndeactivate v 0"
            ),
        ),
        (
            "keys of a wrong size",
            format!(
                "init {d}\n{xts}\nactivate_key v hex:00 0\nactivate_key v hex:{} 0\nactivate_key v - 0\nactivate_key v {same} 0\nsh dmsetup table --showkeys v\ndeactivate v 0",
                "11".repeat(65)
            ),
        ),
        (
            "a passphrase that is a file",
            format!(
                "init {d}\nformat_plain aes xts-plain64 - 64 0 0 512\nactivate_pass v -1 @long 0\nsh dmsetup table --showkeys v\ndeactivate v 0\nactivate_pass v -1 short 0\nsh dmsetup table --showkeys v\ndeactivate v 0\nactivate_pass v -1 - 0\nsh dmsetup table --showkeys v\ndeactivate v 0"
            ),
        ),
        (
            "nothing is activated",
            format!(
                "init {d}\n{xts}\nactivate_pass - -1 passphrase 0\nactivate_key - {key} 0\nkey -1 passphrase\nkey 0 passphrase\nslots\nflags"
            ),
        ),
        (
            "flags",
            format!(
                "init {d}\n{xts}\nactivate_pass v -1 passphrase 0xf8\nsh dmsetup table --showkeys v\ndeactivate v 0\nactivate_pass v -1 passphrase 0x2\nsh dmsetup table --showkeys v\nactivate_pass w -1 passphrase 0x2\ndeactivate w 0\ndeactivate v 0"
            ),
        ),
        (
            "in use",
            format!(
                "sh dmsetup create below --table '0 81920 linear {d} 0'\ninit {d}\n{xts}\nactivate_pass v -1 passphrase 0\ndeactivate v 0\nsh dmsetup remove below"
            ),
        ),
        (
            "twice",
            format!("init {d}\n{xts}\n{xts}\ninfo\nload LUKS1\nload LUKS2\nload -"),
        ),
        (
            "keyring",
            format!(
                "init {d}\nkeyring 1\n{xts}\nactivate_pass v -1 passphrase 0\nsh dmsetup table --showkeys v\ndeactivate v 0\nkeyring 0\nactivate_pass v -1 passphrase 0\nsh dmsetup table --showkeys v\ndeactivate v 0"
            ),
        ),
        (
            "an offset by a call",
            format!(
                "init {d}\ndata_offset 8\n{xts}\ninfo\nactivate_pass v -1 passphrase 0\nsh dmsetup table v\ndeactivate v 0"
            ),
        ),
    ] {
        t.steps(what, "true", &steps);
    }
    t.finish("plain");
}

/// 32 MiB of data, and as much room as the header takes
const SHIFT: u32 = 32768;

#[test]
#[ignore = "wants root in a virtual machine"]
fn luks2_encrypt() {
    if !in_vm() {
        return;
    }
    directory();
    let mut t = Tally::default();
    sh(
        "printf passphrase > pass; printf other > other; printf wrong > wrong; head -c 48M /dev/urandom > plain; truncate -s 48M disk; truncate -s 48M file",
    );
    let d = sh("losetup --show -f disk");
    let quick = "pbkdf pbkdf2 sha256 0 1000 0 0 2";
    let after = |on: &str, size: &str| {
        format!(
            "{}\ndrop\ninit {on}\nload LUKS2\nflags\nslots\nactivate_pass v -1 @pass 0\n\
             sh dmsetup table v | sed 's/ 7:[0-9]* / /'; cmp -n {size} /dev/mapper/v plain\ndeactivate v 0",
            dump(on)
        )
    };
    // What systemd-repart does
    let init = |on: &str, sector: u32| {
        format!(
            "sh rm -f header; truncate -s 4096 header; cat plain > {on}\ninit header\nkeyring 0\nlocking 0\n{quick}\ndata_offset {SHIFT}\n\
             format_new {LUKS_UUID} 64 {sector} label {on} -\nset_flags 8\nadd_own 64 @pass\nreencrypt @pass {SHIFT} {sector} 1\n{}\n\
             drop\ninit {on}\nrestore header",
            dump("header")
        )
    };
    for on in [d.as_str(), "file"] {
        for (size, sector) in [
            ("48M", 4096),
            ("48M", 512),
            ("33M", 4096),
            ("17M", 512),
            ("16781312", 4096),
            ("41M", 1024),
            ("48770048", 512),
            ("16M", 512),
            ("16M", 4096),
        ] {
            let resize = if on == "file" {
                format!("truncate -s {size} plain; truncate -s 0 file")
            } else {
                format!("truncate -s {size} plain disk; losetup -c {d}")
            };
            sh(&format!("head -c 48M /dev/urandom > plain; {resize}"));
            // The first piece of the data is at the end while this goes on, so that much more has to be free.
            let data = format!("$(($(stat -c %s plain) - 2 * {SHIFT} * 512))");
            t.steps(
                &format!("encrypt {on} of {size}, {sector}"),
                "true",
                &format!(
                    "{}\nreencrypt @pass {SHIFT} {sector} 0\nreencrypt_run\n{}",
                    init(on, sector),
                    after(on, &data)
                ),
            );
        }
    }
    sh(&format!("truncate -s 48M plain disk; losetup -c {d}"));
    // Prepared by one, and finished by the other: here it is cryptsetup.
    let begun = init(&d, 4096);
    for (what, steps) in [
        (
            "prepared, not done",
            format!(
                "{begun}\n{}\nload LUKS2\nactivate_pass v -1 @pass 0\n{STATE}\nsh cmp -n 16M /dev/mapper/v plain\nresize v 100\nsuspend v\ndeactivate v 0\nactivate_pass v 0 @wrong 0\nadd -1 - @pass\nset_flags 0\nset_token -1 {{\"type\":\"a\",\"keyslots\":[]}}\nflags\nslots\ndestroy 1",
                dump(&d)
            ),
        ),
        (
            "finished by cryptsetup",
            format!(
                "{begun}\ndrop\nsh cryptsetup reencrypt --batch-mode --resume-only --key-file pass {d} 2>&1 | grep -v Progress\n{}",
                after(&d, "16M")
            ),
        ),
        (
            "a wrong passphrase",
            format!("{begun}\nreencrypt @wrong {SHIFT} 4096 0\nreencrypt_run"),
        ),
        (
            "prepared twice",
            format!("{begun}\nreencrypt @pass {SHIFT} 4096 1"),
        ),
        (
            "in use",
            format!(
                "{begun}\nsh dmsetup create below --table '0 8 linear {d} 0'\nreencrypt @pass {SHIFT} 4096 0\nreencrypt_run\nsh dmsetup remove below"
            ),
        ),
        (
            "nothing to go on with",
            format!("init {d}\nreencrypt_run\nload LUKS2\nreencrypt_run"),
        ),
        (
            "no such volume",
            format!(
                "init {d}\n{quick}\nformat_new {LUKS_UUID} 64 4096 label - -\nadd_own 64 @pass\nreencrypt @pass {SHIFT} 4096 0\nreencrypt_run"
            ),
        ),
    ] {
        t.steps(what, "true", &steps);
    }
    t.finish("luks2_encrypt");
}

/// Volumes that cryptsetup has begun to change, and has left like that
#[test]
#[ignore = "wants root in a virtual machine"]
fn luks2_moving() {
    if !in_vm() {
        return;
    }
    directory();
    let mut t = Tally::default();
    sh(
        "printf passphrase > pass; printf other > other; printf wrong > wrong; truncate -s 64M disk",
    );
    let d = sh("losetup --show -f disk");
    let new = format!(
        "cryptsetup {QUICK} --uuid {LUKS_UUID} luksFormat {d} pass; cryptsetup open --key-file pass {d} v; {RANDOM}; cryptsetup close v"
    );
    let steps = |header: &str| {
        let init = if header.is_empty() {
            format!("init {d}")
        } else {
            format!("init_data {header} {d}")
        };
        format!(
            "{init}\nload LUKS2\ninfo\nslots\nflags\nactivate_pass v -1 @pass 0\n{STATE}\nsh head -c 1M /dev/mapper/v | cmp - random\n\
             drop\ninit_by_name v\ninfo\ndeactivate v 0\ndrop\n{init}\nload LUKS2\nkeyring 0\nactivate_pass v -1 @pass 1\nsh dmsetup table --showkeys v\n\
             deactivate v 0\nactivate_pass v -1 @wrong 0\nactivate_pass - -1 @pass 0\nset_flags 8\nadd -1 - @other\ndestroy 0"
        )
    };
    let reencrypt = "cryptsetup reencrypt --batch-mode --pbkdf pbkdf2 --pbkdf-force-iterations 1000 --key-file pass";
    // Stops in the middle: it takes one time or another until there is something done and something left.
    let part = |options: &str| {
        format!(
            "cat {d} > fresh; for t in 0.05 0.07 0.1 0.15 0.2 0.3 0.4 0.6; do cat fresh > {d}; \
             timeout -s INT $t {reencrypt} --hotzone-size 64K {options} {d} || true; \
             cryptsetup luksDump --dump-json-metadata {d} | jq -e '[.segments[] | select(.flags == null)] | length > 1' >/dev/null && break; done; \
             cryptsetup luksDump {d} | grep online-reencrypt"
        )
    };
    for (what, prepare, header) in [
        (
            "a new key, prepared",
            format!("{new}; {reencrypt} --init-only {d}"),
            "",
        ),
        (
            "a new key, checksums",
            format!("{new}; {}", part("--resilience checksum")),
            "",
        ),
        (
            "a new key, journal",
            format!("{new}; {}", part("--resilience journal")),
            "",
        ),
        (
            "a new key, nothing",
            format!("{new}; {}", part("--resilience none")),
            "",
        ),
        (
            "another cipher",
            format!("{new}; {}", part("--cipher serpent-xts-plain64")),
            "",
        ),
        (
            "another cipher, prepared",
            format!(
                "{new}; {reencrypt} --init-only --cipher aes-cbc-essiv:sha256 --key-size 256 {d}"
            ),
            "",
        ),
        (
            "larger sectors",
            format!(
                "{new}; {reencrypt} --init-only --force-offline-reencrypt --sector-size 4096 {d}"
            ),
            "",
        ),
        (
            "encryption",
            format!(
                "head -c 1M /dev/urandom > random; dd if=random of={d} bs=64k 2>/dev/null; {reencrypt} --encrypt --uuid {LUKS_UUID} --init-only --reduce-device-size 32M {d}; cryptsetup close v 2>/dev/null || true"
            ),
            "",
        ),
        (
            "encryption with a header of its own",
            format!(
                "head -c 1M /dev/urandom > random; dd if=random of={d} bs=64k 2>/dev/null; rm -f header; {reencrypt} --encrypt --uuid {LUKS_UUID} --init-only --header header {d}"
            ),
            "header",
        ),
        (
            "decryption",
            format!(
                "{new}; rm -f header; cryptsetup luksHeaderBackup --header-backup-file header {d}; {reencrypt} --decrypt --init-only --header header {d}"
            ),
            "header",
        ),
        (
            "decryption, the header goes away",
            format!("{new}; rm -f header; {reencrypt} --decrypt --init-only --header header {d}"),
            "header",
        ),
    ] {
        sh(&format!(
            "{prepare}; cat {d} > begun; rm -f header-begun; [ ! -e header ] || cp header header-begun"
        ));
        let again = format!("cat begun > {d}; [ ! -e header-begun ] || cp header-begun header");
        t.steps(what, &again, &steps(header));
        sh("rm -f header");
    }
    t.finish("luks2_moving");
}
