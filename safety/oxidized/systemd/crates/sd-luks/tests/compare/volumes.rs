//! LUKS1, plain volumes, and volumes that are being encrypted.

use super::{LUKS_UUID, QUICK, dump};
use crate::harness::*;

const RANDOM: &str =
    "head -c 1M /dev/urandom > random; dd if=random of=/dev/mapper/v bs=64k 2>/dev/null";

#[test]
#[ignore = "wants root in a virtual machine"]
fn luks1_open() {
    need_vm();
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
             cryptsetup open {separate} --key-file pass {d} v; {RANDOM}; cryptsetup close v; rm -f vk; \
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
    need_vm();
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
    need_vm();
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
    need_vm();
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
             deactivate v 0\nactivate_pass v -1 @wrong 0\nactivate_pass - -1 @pass 0\nset_flags 8\nadd -1 - @other\n\
             activate_token v - - 0\nsh dmsetup table --showkeys v 2>/dev/null; dmsetup remove v 2>/dev/null || true\ndestroy 0"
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
            "a new key, prepared, and a token",
            format!(
                "{new}; keyctl add user xtest passphrase @u; cryptsetup token add --key-description xtest --key-slot 0 {d}; {reencrypt} --init-only {d}"
            ),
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
            "the first cipher, prepared",
            format!(
                "{}; {reencrypt} --init-only --cipher aes-xts-plain64 --key-size 512 {d}",
                new.replace("luksFormat", "--cipher null luksFormat")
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
                "rm -f header; cryptsetup {QUICK} --uuid {LUKS_UUID} --header header luksFormat {d} pass; cryptsetup open --header header --key-file pass {d} v; \
                 {RANDOM}; cryptsetup close v; {reencrypt} --decrypt --init-only --header header {d}"
            ),
            "header",
        ),
        (
            "decryption that is finished",
            format!(
                "rm -f header; cryptsetup {QUICK} --uuid {LUKS_UUID} --header header luksFormat {d} pass; cryptsetup open --header header --key-file pass {d} v; \
                 {RANDOM}; cryptsetup close v; {reencrypt} --decrypt --header header {d}; cryptsetup luksDump header | head -40 >&2"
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

/// What `cryptsetup` makes with all that it can be told must not be refused here, whatever else is stricter: somebody could open it yesterday.
/// Each line is a command for `cryptsetup`, of which some do not work with every kernel or library: then there is no volume.
#[test]
#[ignore = "wants root in a virtual machine"]
fn written_by_cryptsetup() {
    need_vm();
    directory();
    let mut t = Tally::default();
    sh(
        "printf passphrase > pass; printf other > other; printf '\\344\\377 a/b' > bytes; truncate -s 64M disk; head -c 4000 /dev/urandom > long",
    );
    let d = sh("losetup --show -f disk");
    let format = |options: &str| {
        format!("cryptsetup {QUICK} --uuid {LUKS_UUID} {options} luksFormat {d} pass")
    };
    let add = |options: &str| {
        format!("cryptsetup {QUICK} luksAddKey --key-file pass {options} {d} other")
    };
    let mut commands: Vec<(String, String)> = Vec::new();
    for hash in [
        "sha1",
        "SHA1",
        "sha-1",
        "sha224",
        "sha256",
        "SHA256",
        "SHA-256",
        "SHA2-256",
        "sha384",
        "sha512",
        "SHA2-512/256",
        "sha512-224",
        "sha512-256",
        "sha3-224",
        "sha3-256",
        "SHA3-384",
        "sha3-512",
        "ripemd160",
        "RIPEMD-160",
        "rmd160",
        "whirlpool",
        "blake2b-512",
        "blake2b512",
        "blake2s-256",
        "BLAKE2S-256",
        "blake2b-256",
        "sm3",
        "stribog512",
        "md5",
        "md4",
        "shake256",
        "KECCAK-256",
        "md5-sha1",
        "sha2-256",
    ] {
        commands.push((format!("hash {hash}"), format(&format!("--hash {hash}"))));
        commands.push((
            format!("hash {hash}, Argon2"),
            format!("{}; cryptsetup luksAddKey --batch-mode --hash {hash} --pbkdf argon2id --pbkdf-force-iterations 4 --pbkdf-memory 32 --pbkdf-parallel 1 --key-file pass {d} other", format("")),
        ));
    }
    for cipher in [
        "aes-xts-plain --key-size 256",
        "aes-xts-plain64 --key-size 256",
        "aes-xts-plain64be --key-size 512",
        "aes-xts-essiv:sha256 --key-size 512",
        "aes-xts-benbi --key-size 512",
        "aes-xts-null --key-size 512",
        "aes-ecb --key-size 256",
        "aes-cbc-plain --key-size 192",
        "aes-cbc-essiv:sha512 --key-size 256",
        "aes-cbc-benbi --key-size 256",
        "aes-cbc-tcw --key-size 640",
        "aes --key-size 256",
        "aes-plain --key-size 256",
        "aes-lrw-benbi --key-size 384",
        "aes-ctr-plain64 --key-size 256",
        "serpent-xts-plain64 --key-size 512",
        "twofish-xts-plain64 --key-size 512",
        "camellia-xts-plain64 --key-size 512",
        "aria-xts-plain64 --key-size 512",
        "sm4-xts-plain64 --key-size 256",
        "blowfish-cbc-plain64 --key-size 256",
        "des3_ede-cbc-plain64 --key-size 192",
        "cast5-cbc-plain64 --key-size 128",
        "aes-adiantum-plain64 --key-size 256",
        "xchacha12,aes-adiantum-plain64 --key-size 256 --sector-size 4096",
        "xchacha20,aes-adiantum-plain64 --key-size 256 --sector-size 4096",
        "aes-hctr2-plain64 --key-size 256 --sector-size 4096",
        "'capi:xts(aes)-plain64' --key-size 512",
        "'capi:cbc(serpent)-essiv:sha256' --key-size 256",
        "'capi:adiantum(xchacha20,aes)-plain64' --key-size 256 --sector-size 4096",
        "aes-xts-random --key-size 512",
        "aes-eboiv --key-size 256",
        "aes-cbc-eboiv --key-size 256",
    ] {
        commands.push((
            format!("cipher {cipher}"),
            format(&format!("--cipher {cipher}")),
        ));
        let one = cipher.split(" --key-size ").collect::<Vec<_>>();
        let size = one[1].split(' ').next().unwrap();
        commands.push((
            format!("a slot with {cipher}"),
            format!(
                "{}; {}",
                format(""),
                add(&format!(
                    "--keyslot-cipher {} --keyslot-key-size {size}",
                    one[0]
                ))
            ),
        ));
    }
    for options in [
        "--integrity hmac-sha1",
        "--integrity hmac-sha256",
        "--integrity hmac-sha512",
        "--integrity hmac-sha256 --integrity-key-size 128",
        "--integrity cmac-aes",
        "--cipher aes-gcm-random --integrity aead --key-size 256",
        "--cipher aes-ccm-random --integrity aead --key-size 256",
        "--cipher aegis128-random --integrity aead --key-size 128",
        "--cipher aegis256-random --integrity aead --key-size 256",
        "--cipher chacha20-random --integrity poly1305 --key-size 256",
        "--cipher chacha20-plain64 --integrity poly1305 --key-size 256",
        "--cipher aes-xts-random --integrity hmac-sha256",
        "--integrity hmac-sha256 --integrity-no-journal",
        "--integrity hmac-sha256 --sector-size 4096",
        "--integrity hmac-sha256 --sector-size 4096 --cipher aes-xts-random --integrity-legacy-padding",
        "--luks2-metadata-size 16k",
        "--luks2-metadata-size 32k",
        "--luks2-metadata-size 128k",
        "--luks2-metadata-size 1m",
        "--luks2-metadata-size 4m",
        "--luks2-keyslots-size 256k",
        "--luks2-keyslots-size 0",
        "--luks2-keyslots-size 40m",
        "--luks2-metadata-size 4m --luks2-keyslots-size 256k",
        "--offset 0",
        "--offset 1024",
        "--offset 65536",
        "--align-payload 1",
        "--align-payload 4096",
        "--sector-size 2048",
        "--volume-key-file long --key-size 1024",
        "--use-random",
        "--label ' x\u{e4} ' --subsystem '\"'",
        "--type luks1",
        "--type luks1 --hash whirlpool",
        "--type luks1 --cipher serpent-cbc-plain",
        "--type luks1 --hash SHA256",
        "--type luks1 --hash sm3",
        "--type luks1 --hash sha512-256",
    ] {
        commands.push((options.to_owned(), format(options)));
    }
    let new = format("");
    for (what, then) in [
        (
            "Argon2i",
            add("").replace(
                "--pbkdf pbkdf2 --pbkdf-force-iterations 1000",
                "--pbkdf argon2i --pbkdf-force-iterations 4 --pbkdf-memory 1000 --pbkdf-parallel 3",
            ),
        ),
        ("a slot far behind", add("--new-key-slot 31")),
        (
            "small unbound keys",
            format!(
                "{}; {}",
                add("--unbound --key-size 8"),
                add("--unbound --key-size 40 --new-key-slot 7")
            ),
        ),
        (
            "large unbound keys",
            format!(
                "{}; {}",
                add("--unbound --key-size 16384"),
                add("--unbound --key-size 32000")
            ),
        ),
        (
            "a slot that is never tried",
            format!(
                "{}; cryptsetup config --priority ignore --key-slot 1 {d}",
                add("")
            ),
        ),
        (
            "only slots that are not tried",
            format!("cryptsetup config --priority ignore --key-slot 0 {d}"),
        ),
        ("no slot", format!("cryptsetup erase --batch-mode {d}")),
        (
            "the first slot is gone",
            format!(
                "{}; cryptsetup luksKillSlot --batch-mode {d} 0",
                add("--new-key-slot 9")
            ),
        ),
        (
            "a slot that was converted",
            format!(
                "cryptsetup luksConvertKey --batch-mode --pbkdf argon2id --pbkdf-force-iterations 4 --pbkdf-memory 32 --pbkdf-parallel 1 --key-file pass {d}"
            ),
        ),
        (
            "all slots",
            "for i in $(seq 31); do ADD || break; done".replace("ADD", &add("")),
        ),
        (
            "a token for a key",
            format!(
                "cryptsetup token add --key-description 'a: \\ \" %s' {d}; cryptsetup token add --key-description \"$(cat bytes)\" {d}"
            ),
        ),
        (
            "tokens of others",
            format!(
                "printf '%s' '{{\"type\":\"x\",\"keyslots\":[\"0\"],\"a\":1,\"a\":[1.5,1e+99,99999999999999999999,null,{{\"b\":{{}}}}]}}' | cryptsetup token import {d}; printf '{{\"type\":\"\\344\",\"keyslots\":[]}}' | cryptsetup token import --token-id 31 {d}"
            ),
        ),
        (
            "too many tokens",
            format!(
                "for i in $(seq 32); do cryptsetup token add --key-description x {d} || exit 1; done"
            ),
        ),
        (
            "options that stay",
            format!(
                "cryptsetup open --key-file pass --persistent --allow-discards --perf-no_read_workqueue --perf-high_priority {d} v; cryptsetup close v"
            ),
        ),
        (
            "other names",
            format!("cryptsetup config --label \"$(cat bytes)\" --subsystem x {d}"),
        ),
        (
            "another UUID",
            format!(
                "cryptsetup luksUUID --batch-mode --uuid 11111111-2222-3333-4444-555555555555 {d}"
            ),
        ),
        (
            "a new key",
            format!("cryptsetup reencrypt {QUICK} --key-file pass {d}"),
        ),
        (
            "another cipher later",
            format!(
                "cryptsetup reencrypt {QUICK} --key-file pass --cipher aes-cbc-essiv:sha256 --key-size 256 --hash sha512 {d}"
            ),
        ),
        (
            "less at the end",
            format!("cryptsetup reencrypt {QUICK} --key-file pass --reduce-device-size 8M {d}"),
        ),
        (
            "part of the device",
            format!("cryptsetup reencrypt {QUICK} --key-file pass --device-size 8M {d}"),
        ),
        (
            "only a new header",
            format!("cryptsetup reencrypt {QUICK} --keep-key --hash sha512 --key-file pass {d}"),
        ),
    ] {
        commands.push((what.to_owned(), format!("{new}; {then}")));
    }
    commands.push((
        "encrypted in place".into(),
        format!(
            "cryptsetup reencrypt {QUICK} --encrypt --reduce-device-size 32M --key-file pass {d}"
        ),
    ));
    commands.push((
        "from LUKS1".into(),
        format!(
            "{}; cryptsetup convert --batch-mode --type luks2 {d}",
            format("--type luks1")
        ),
    ));
    commands.push((
        "from LUKS1, with a smaller key".into(),
        format!(
            "{}; cryptsetup convert --batch-mode --type luks2 {d}",
            format("--type luks1 --key-size 256 --cipher aes-cbc-plain64")
        ),
    ));
    commands.push((
        "to LUKS1".into(),
        format!(
            "{}; cryptsetup convert --batch-mode --type luks1 {d}",
            format("--luks2-keyslots-size 4m --sector-size 512")
        ),
    ));
    let (mut opened, mut missing) = (0, Vec::new());
    for (what, command) in &commands {
        if !is_wanted(&what.replace('\'', "")) {
            continue;
        }
        sh(&format!(
            "cryptsetup close v 2>/dev/null || true; dd if=/dev/zero of={d} bs=1M 2>/dev/null || true"
        ));
        std::fs::write("command", command).unwrap();
        if !sh("sh -e command >log 2>&1 || echo failed; cryptsetup close v 2>/dev/null || true")
            .is_empty()
        {
            missing.push(format!("{what}: {}", sh("tail -n 1 log")));
            continue;
        }
        sh(&format!("cp {d} made"));
        // With hashes this short libcryptsetup takes any passphrase: docs/DEVIATIONS.md.
        let wrong = if matches!(what.as_str(), "hash md4" | "hash md5") {
            ""
        } else {
            "key -1 @other\n"
        };
        let ours = t.steps(
            what,
            &format!("cat made > {d}"),
            &format!(
                "init {d}\nload -\ninfo\nslots\nflags\ntoken 0\ntoken 1\nkey -1 @pass\nkey 0 @pass\n{wrong}key 1 @other\nkey 7 @other\nactivate_pass v -1 @pass 0\n{STATE}\n\
                 deactivate v 0\nset_flags 8\nsh cryptsetup luksDump {d} 2>&1 | grep -v Epoch | grep -E '^[A-Z]' || true"
            ),
        );
        opened += usize::from(ours.contains("> activate_pass v -1 @pass 0\nok"));
    }
    for m in &missing {
        println!("cryptsetup does not make this: {m}");
    }
    println!(
        "written_by_cryptsetup: {} commands, {} made a volume, {opened} of these are opened by us",
        commands.len(),
        t.count()
    );
    t.finish("written_by_cryptsetup");
}
