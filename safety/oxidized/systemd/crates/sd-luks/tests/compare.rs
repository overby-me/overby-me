//! The crate and libcryptsetup, given the same to do. Both have to say the same, set up the same tables, and understand what the
//! other one has written.
//!
//! These tests are ignored since they need `libcryptsetup.so.12` where `dlopen()` finds it, and most of them root in a virtual machine
//! with `dmsetup`, `cryptsetup`, `veritysetup` and `integritysetup`: docs/TESTING.md. Each side runs in a process of its own, which is this
//! program again.

#![cfg(not(cryptsetup_in_rust))]

#[path = "compare/damage.rs"]
mod damage;
#[path = "../../sd-crypt/tests/compare/harness.rs"]
mod harness;
#[path = "compare/volumes.rs"]
mod volumes;

use harness::*;
use sd_basic::Errno;

mod with_library {
    use sd_shared::cryptsetup_util::*;
    include!("../../sd-crypt/tests/compare/steps.rs");
    include!("compare/steps.rs");
}

mod with_crate {
    use sd_luks::*;
    include!("../../sd-crypt/tests/compare/steps.rs");
    include!("compare/steps.rs");
}

/// compare/token-plugin.c in Rust, since nothing is loaded for the crate
struct Mock;

fn field<'a>(json: &'a str, name: &str) -> Option<&'a str> {
    let (_, rest) = json.split_once(&format!("\"{name}\":\""))?;
    rest.split_once('"').map(|(value, _)| value)
}

impl sd_luks::token::Handler for Mock {
    unsafe fn open(
        &self,
        token: std::ffi::c_int,
        json: &str,
        pin: Option<&[u8]>,
        usrptr: *mut std::ffi::c_void,
    ) -> sd_basic::Result<sd_basic::memory_util::Erased> {
        let user = if usrptr.is_null() {
            c"nobody"
        } else {
            // SAFETY: compare/steps.rs passes a string.
            unsafe { std::ffi::CStr::from_ptr(usrptr.cast()) }
        };
        let text = String::from_utf8_lossy(pin.unwrap_or_default());
        eprintln!(
            "plugin: token {token}, PIN {text}, for {}",
            user.to_string_lossy()
        );
        if let Some(wanted) = field(json, "pin") {
            match pin {
                None => return Err(Errno::ENOANO),
                Some(pin) if pin != wanted.as_bytes() => return Err(Errno::EPERM),
                Some(_) => {}
            }
        }
        if let Some(result) = field(json, "result") {
            return Err(Errno::from_raw(-result.parse::<i32>().unwrap()));
        }
        let pass = field(json, "pass").ok_or(Errno::EINVAL)?;
        Ok(sd_basic::memory_util::Erased::from(
            pass.as_bytes().to_vec(),
        ))
    }

    fn validate(&self, json: &str) -> bool {
        !json.contains("\"invalid\"")
    }
}

/// Not a test: the process that [`run()`] starts.
#[test]
#[ignore = "started by the others"]
fn child() {
    let Ok(steps) = std::env::var("STEPS") else {
        return;
    };
    // A header may ask for four gigabytes. Whether that is there must not depend on the machine.
    let limit = 3 << 30;
    nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_AS, limit, limit).unwrap();
    sd_basic::log::log_setup();
    if std::env::var("SYSTEMD_CRYPTSETUP_TOKEN_PATH").is_ok() {
        for kind in ["mock", "mocka"] {
            sd_luks::token::register(kind, &Mock).unwrap();
        }
    }
    match std::env::var("SIDE").unwrap().as_str() {
        "Library" => with_library::run(&steps),
        _ => with_crate::run(&steps),
    }
}

/// The header as cryptsetup understands it, without what is random
fn dump(file: &str) -> String {
    format!(
        "sh cryptsetup luksDump {file} 2>&1 | sed -n '1,/^Flags/p'; cryptsetup luksDump --dump-json-metadata {file} 2>&1 | jq -c \
         'walk(if type == \"object\" then del(.salt, .digest) else . end)'; stat -c %s {file}"
    )
}

const LUKS_UUID: &str = "0d318174-56b0-4d6e-a324-ac1e7e7d235d";
const QUICK: &str = "--batch-mode --pbkdf pbkdf2 --pbkdf-force-iterations 1000";

#[test]
#[ignore = "wants root in a virtual machine"]
fn luks2_open() {
    need_vm();
    directory();
    let mut t = Tally::default();
    sh("printf passphrase > pass; printf other > other; truncate -s 40M disk plain");
    let d = sh("losetup --show -f disk");
    let volume = |options: &str| {
        sh(&format!(
            "cryptsetup {QUICK} --uuid {LUKS_UUID} {options} luksFormat {d} pass; cryptsetup open --key-file pass {d} v; \
             head -c 1M /dev/urandom > random; dd if=random of=/dev/mapper/v bs=64k 2>/dev/null; cryptsetup close v"
        ));
    };
    let whole = |flags: &str| {
        format!(
            "init {d}\nload -\ninfo\nslots\nflags\nactivate_pass v -1 @pass {flags}\n{STATE}\nsh head -c 1M /dev/mapper/v | cmp - random\n\
             drop\nsh dmsetup table --showkeys v\ninit_by_name v\ninfo\nslots\ndeactivate v 0\nsh dmsetup ls"
        )
    };
    for options in [
        "",
        "--key-size 256",
        "--cipher aes-cbc-essiv:sha256 --key-size 256",
        "--cipher aes-cbc-plain64 --key-size 128",
        "--cipher serpent-xts-plain64",
        "--cipher twofish-xts-plain64 --key-size 256",
        "--cipher capi:xts(aes)-plain64",
        "--sector-size 512",
        "--sector-size 1024",
        "--sector-size 2048",
        "--sector-size 4096",
        "--hash sha512",
        "--hash sha1",
        "--hash whirlpool",
        "--pbkdf argon2id --pbkdf-force-iterations 4 --pbkdf-memory 32 --pbkdf-parallel 1",
        "--pbkdf argon2i --pbkdf-force-iterations 5 --pbkdf-memory 100000 --pbkdf-parallel 2",
        "--luks2-metadata-size 64k",
        "--luks2-metadata-size 4m",
        "--luks2-keyslots-size 1m",
        "--offset 8192",
        "--label foo --subsystem bar",
        "--keyslot-cipher aes-cbc-plain64 --keyslot-key-size 256",
    ] {
        volume(&options.replace('(', "'('").replace(')', "')'"));
        t.steps(&format!("format {options}"), "true", &whole("0"));
    }
    volume("");
    for flags in [
        "1",
        "8",
        "16",
        "64",
        "128",
        "0x1000000",
        "0x2000000",
        "0x30000c8",
        "0x800",
        "0x80000",
        "0x1000",
    ] {
        t.steps(&format!("flags {flags}"), "true", &whole(flags));
    }
    sh(&format!(
        "cryptsetup open --key-file pass --allow-discards --perf-same_cpu_crypt --perf-no_read_workqueue --persistent {d} v; \
         cryptsetup close v"
    ));
    t.steps("persistent flags", "true", &whole("0"));
    sh(&format!("head -c 16M {d} > header-now"));
    for (what, steps) in [
        (
            "flags are changed",
            "flags\nset_flags 0\nflags\nset_flags 0x3000008\nflags\nset_flags 0x100\nflags\nset_flags 1\nflags",
        ),
        (
            "without the keyring",
            "keyring 0\nactivate_pass v -1 @pass 0\nsh dmsetup table --showkeys v\ndeactivate v 0",
        ),
        (
            "without locks",
            "locking 0\nactivate_pass v -1 @pass 0\nsh dmsetup table --showkeys v; ls /run/cryptsetup\ndeactivate v 0",
        ),
    ] {
        t.steps(
            what,
            &format!("dd if=header-now of={d} bs=1M conv=notrunc,fsync 2>/dev/null"),
            &format!("init {d}\nload LUKS2\n{steps}\n{}", dump(&d)),
        );
    }

    volume("");
    sh(&format!(
        "cryptsetup {QUICK} luksAddKey --key-file pass --key-slot 0 --new-key-slot 7 {d} other; cryptsetup {QUICK} luksAddKey \
         --unbound --key-size 256 --key-slot 9 {d} other; cryptsetup luksDump --batch-mode --dump-volume-key --volume-key-file vk --key-file pass {d}"
    ));
    let key = "@vk";
    let load = format!("init {d}\nload LUKS2");
    for (what, steps) in [
        (
            "slots",
            "slots\nkey -1 @pass\nkey -1 @other\nkey 0 @other\nkey 7 @other\nkey 9 @other\nkey 5 @other\nkey 32 @other\nkey -2 @other\nkey -1 -\nkey 0 -",
        ),
        (
            "keys in the keyring",
            "keys\nactivate_pass - -1 @pass 0\nkeys\nkey -1 @pass\nkeys\nactivate_pass v -1 @pass 0\nkeys\nsuspend v\nkeys\nresume v @vk\nkeys\n\
             activate_pass - -1 @pass 0\nkeys\ndeactivate v 0\nkeys\nactivate_pass v -1 @pass 0\nactivate_pass v -1 @pass 0\nkeys\nsh dmsetup remove v\nkeys",
        ),
        (
            "checked only",
            "activate_pass - -1 @pass 0\nactivate_pass - -1 @other 0\nactivate_pass - 0 @other 0\nactivate_pass - 9 @other 0\nactivate_pass - 3 @other 0\nactivate_pass - -1 wrong 0",
        ),
        (
            "activated with another slot",
            "activate_pass v 7 @other 0\ndeactivate v 0\nactivate_pass v 9 @other 0\nactivate_pass v 0 @other 0\nactivate_pass v 40 @other 0\nsh dmsetup ls",
        ),
        (
            "volume key",
            &format!(
                "activate_key - {key} 0\nactivate_key - hex:00 0\nactivate_key - - 0\nactivate_key v {key} 0\nsh dmsetup table v\nactivate_key v {key} 0\nactivate_pass v -1 @pass 0\nactivate_key w {key} 0\nactivate_pass w -1 @pass 0\ndeactivate v 0\ndeactivate w 0"
            ),
        ),
        (
            "wrong volume key",
            "activate_key v hex:0000000000000000000000000000000000000000000000000000000000000000 0\nactivate_key v @random 0\nactivate_own v 64 0",
        ),
        (
            "in the keyring",
            &format!(
                "activate_key - {key} 0x800\nsh keyctl show @t | wc -l\nactivate_key v {key} 0x800\nsh dmsetup table v\ndeactivate v 0"
            ),
        ),
        (
            "link",
            "link xtest user @u\nactivate_pass v -1 @pass 0\nsh keyctl print %user:xtest | md5sum; keyctl purge user xtest\ndeactivate v 0",
        ),
        (
            "link to logon",
            "link x:test logon @s\nactivate_pass - -1 @pass 0\nlink x - @u\nlink x foo @u\nlink x user @x\nlink x user -\nlink x logon %:nosuch",
        ),
        (
            "suspended",
            &format!(
                "activate_pass v -1 @pass 0\nsuspend v\nsh dmsetup table --showkeys v; dmsetup info -c --noheadings -o suspended v\nsuspend v\nresume v hex:00\nresume v {key}\nresume v {key}\nsh dmsetup table --showkeys v; head -c 1M /dev/mapper/v | cmp - random\ndeactivate v 0\nsuspend v\nresume v {key}"
            ),
        ),
        (
            "suspended without the keyring",
            &format!(
                "keyring 0\nactivate_pass v -1 @pass 0\nsuspend v\nresume v {key}\nsh dmsetup table --showkeys v\ndeactivate v 0"
            ),
        ),
        (
            "suspended and closed",
            "activate_pass v -1 @pass 0\nsuspend v\ndeactivate v 0\nsh dmsetup ls",
        ),
        (
            "resized",
            "activate_pass v -1 @pass 0\nresize v 1000\nsh dmsetup table v\nresize v 0\nsh dmsetup table v\nresize v 999\nsh dmsetup table v\nresize v 99999999\nresize v 999\nsh dmsetup table v\nresize /dev/mapper/v 0\nsh dmsetup table v\nresize v 999\nresize /dev/dm-0 0\nsh dmsetup table v\nresize /dev/nosuch 0\ndeactivate v 0\nresize v 0",
        ),
        (
            "resized with a new size below",
            "activate_pass v -1 @pass 0\nsh truncate -s 50M disk\nresize v 0\nsh dmsetup table v; truncate -s 40M disk\nresize v 0\nsh dmsetup table v\ndeactivate v 0",
        ),
        (
            "resized without the keyring",
            "keyring 0\nactivate_pass v -1 @pass 0\nresize v 1000\nsh dmsetup table --showkeys v\ndeactivate v 0",
        ),
        (
            "resized while it is suspended",
            &format!(
                "activate_pass v -1 @pass 0\nsuspend v\nresize v 0\nresize v 1000\nresume v {key}\nresize v 1000\nsh dmsetup table v\ndeactivate v 0"
            ),
        ),
        (
            "in use",
            "activate_pass v -1 @pass 0\nsh (sleep 7 </dev/mapper/v >/dev/null 2>&1 &) ; sleep 0.5\ndeactivate v 0\ndeactivate v 1\nsh dmsetup table v; sleep 7; dmsetup ls",
        ),
        ("not loaded", "init /dev/null\ninfo"),
        (
            "other types",
            "load LUKS1\ninfo\nload BITLK\nload LUKS2\nload -\ninfo\nload_integrity 0 0 crc32c\nload_verity 0 - 0 0\ninfo",
        ),
    ] {
        t.steps(what, "keyctl purge user xtest >/dev/null 2>&1; truncate -s 40M disk; losetup -c $(losetup -j disk | cut -d: -f1)", &format!("{load}\n{steps}"));
    }
    // By somebody else, who has not opened it
    let begin = format!("sh cryptsetup open --key-file pass {d} v");
    let end = "sh dmsetup table v; cryptsetup close v";
    for (what, steps) in [
        (
            "resize an active one",
            format!("init {d}\nload LUKS2\nresize v 1000\nresize v 0"),
        ),
        (
            "resize an active one with the key",
            format!("init {d}\nload LUKS2\nactivate_key - {key} 0x800\nresize v 1000\nresize v 0"),
        ),
        (
            "resize by name",
            format!("init_by_name v\ninfo\nactivate_key - {key} 0x800\nresize v 1000\nresize v 0"),
        ),
        (
            "suspend by name",
            format!("init_by_name v\nsuspend v\nresume v {key}\nkey -1 @pass\nslots"),
        ),
    ] {
        t.steps(what, "true", &format!("{begin}\n{steps}\n{end}"));
    }
    let begin = format!("sh cryptsetup open --disable-keyring --key-file pass {d} v");
    t.steps(
        "resize an active one with the key in its table",
        "true",
        &format!("{begin}\ninit {d}\nload LUKS2\nresize v 1000\nresize v 0\n{end}"),
    );
    let large = sh("losetup --sector-size 4096 --show -f disk");
    t.steps(
        "a size that the disk cannot have",
        "true",
        &format!(
            "init {large}\nload LUKS2\nactivate_pass v -1 @pass 0\nresize v 1000\nresize v 1001\nresize v 0\nsh dmsetup table v\ndeactivate v 0"
        ),
    );

    // The header is somewhere else.
    sh(&format!(
        "cryptsetup {QUICK} --uuid {LUKS_UUID} luksFormat --header header plain pass"
    ));
    let p = sh("losetup --show -f plain");
    for steps in [
        format!("init_data header {p}\nload LUKS2\ninfo\nactivate_pass v -1 @pass 0\n{STATE}\ndrop\ninit_by_name v\ninfo\nslots\ndeactivate v 0"),
        format!("init header\nload LUKS2\ninfo\nset_data {p}\ninfo\nactivate_pass v -1 @pass 0\nsh dmsetup table v\ndeactivate v 0"),
        "init_data header plain\nload LUKS2\ninfo\nactivate_pass v -1 @pass 0\nsh dmsetup table v; losetup -ln -O BACK-FILE,AUTOCLEAR,LOG-SEC,RO | sort\ndeactivate v 0".to_owned(),
        "init header\nload LUKS2\nactivate_pass v -1 @pass 0\nsh dmsetup table v\ndeactivate v 0".to_owned(),
    ] {
        t.steps("detached header", "true", &steps);
    }
    // Tags for each sector
    sh("losetup -D; truncate -s 60M tags");
    let d = sh("losetup --show -f tags");
    for options in [
        "--integrity hmac-sha256",
        "--integrity hmac-sha512 --sector-size 4096",
        "--integrity hmac-sha256 --cipher aes-xts-random",
        "--integrity hmac-sha256 --sector-size 1024",
    ] {
        sh(&format!(
            "cryptsetup {QUICK} --uuid {LUKS_UUID} {options} luksFormat {d} pass; rm -f vk; cryptsetup luksDump --batch-mode --dump-volume-key \
             --volume-key-file vk --key-file pass {d}"
        ));
        for flags in ["0", "1", "0x1000"] {
            t.steps(&format!("{options}, flags {flags}"), "true", &format!(
                "init {d}\nload LUKS2\ninfo\nslots\nactivate_pass v -1 @pass {flags}\n{STATE}\nsh dmsetup table --showkeys; dmsetup info -c --noheadings -o name,uuid,readonly; \
                 udevadm info -q property /dev/mapper/v_dif | grep ^DM_\ndrop\ninit_by_name v\ninfo\nresize v 1000\nsuspend v\nsh dmsetup info -c --noheadings -o name,suspended\nresume v @vk\nsh dmsetup info -c \
                 --noheadings -o name,suspended; sha256sum < /dev/mapper/v\ndeactivate v 0\nsh dmsetup ls"
            ));
        }
    }
    // On a device of dm-integrity that does not belong to the volume, and in the second case has room for tags from others.
    let steps = |d: &str| {
        format!(
            "init {d}\nload LUKS2\ninfo\nslots\nactivate_pass v -1 @pass 0\n{STATE}\ndrop\ninit_by_name v\ninfo\nslots\nresize v 1000\nsuspend v\n\
             resume v @vk\nsh sha256sum < /dev/mapper/v\ndeactivate v 0\nadd -1 @vk @other\nactivate_pass v -1 @other 8\nsh dmsetup table\ndeactivate v 0\nsh dmsetup ls"
        )
    };
    for (what, prepare, options) in [
        (
            "on dm-integrity",
            format!("integritysetup format --batch-mode {d}; integritysetup open {d} below"),
            "",
        ),
        (
            "tags in the metadata of the disk",
            format!(
                "dd if=/dev/zero of={d} bs=1M count=8; dmsetup create below --table '0 81920 integrity {d} 0 64 J 2 block_size:4096 fix_padding'"
            ),
            "--integrity hmac-sha256 --integrity-inline --sector-size 4096",
        ),
    ] {
        sh(&format!(
            "{prepare}; cryptsetup {QUICK} --uuid {LUKS_UUID} {options} luksFormat /dev/mapper/below pass; rm -f vk; \
             cryptsetup luksDump --batch-mode --dump-volume-key --volume-key-file vk --key-file pass /dev/mapper/below; \
             cryptsetup luksHeaderBackup /dev/mapper/below --header-backup-file {}.header",
            what.replace(' ', "-")
        ));
        let again = format!(
            "cryptsetup luksHeaderRestore --batch-mode /dev/mapper/below --header-backup-file {}.header",
            what.replace(' ', "-")
        );
        t.steps(what, &again, &steps("/dev/mapper/below"));
        sh("dmsetup remove --retry below");
    }
    sh(&format!(
        "cryptsetup {QUICK} --uuid {LUKS_UUID} --integrity hmac-sha256 luksFormat {d} pass"
    ));
    sh(&format!(
        "cryptsetup open --integrity-no-journal --persistent --key-file pass {d} v; cryptsetup close v"
    ));
    t.steps("no journal for the tags", "true", &format!("init {d}\nload LUKS2\nflags\nactivate_pass v -1 @pass 0\nsh dmsetup table\ndeactivate v 0"));
    t.finish("luks2_open");
}

/// The metadata changed with jq, and both copies made valid again, as far as that goes: this is to be refused for what is in it.
fn forge(from: &str, to: &str, jq: &str) {
    use sd_crypt::hash::Hash;
    let mut b = std::fs::read(from).unwrap();
    let size = u64::from_be_bytes(b[8..16].try_into().unwrap()) as usize;
    let end = 4096 + b[4096..size].iter().position(|b| *b == 0).unwrap();
    std::fs::write("in.json", &b[4096..end]).unwrap();
    std::fs::write("filter.jq", jq).unwrap();
    sh("jq -c -j -f filter.jq in.json > out.json");
    let json = std::fs::read("out.json").unwrap();
    assert!(json.len() < size - 4096, "{jq}");
    for copy in [0, size] {
        let c = &mut b[copy..copy + size];
        c[4096..].fill(0);
        c[4096..4096 + json.len()].copy_from_slice(&json);
        c[448..512].fill(0);
        let sum = Hash::Sha256.digest(&[c]);
        c[448..480].copy_from_slice(&sum);
    }
    std::fs::write(to, &b).unwrap();
}

/// Changes of the metadata with which a header is still valid, or no longer.
const FORGERIES: &[&str] = &[
    ".",
    "del(.keyslots)",
    "del(.tokens)",
    "del(.segments)",
    "del(.digests)",
    "del(.config)",
    ".keyslots = []",
    ".tokens = 1",
    ".segments = null",
    ".digests = \"x\"",
    ".config = {}",
    ".segments = {}",
    ".digests = {}",
    ".keyslots = {}",
    ".tokens = {}",
    ".unknown = {\"a\": 1}",
    ".config.unknown = 1",
    ".keyslots[\"0\"].unknown = 1",
    ".segments[\"0\"].unknown = 1",
    ".digests[\"0\"].unknown = [1]",
    // names
    ".keyslots.x = .keyslots[\"0\"]",
    ".tokens.x = {type: \"a\", keyslots: []}",
    ".tokens[\"01\"] = {type: \"a\", keyslots: []}",
    ".tokens[\"31\"] = {type: \"a\", keyslots: []}",
    ".tokens[\"32\"] = {type: \"a\", keyslots: []}",
    ".tokens[\"-1\"] = {type: \"a\", keyslots: []}",
    ".tokens[\"\"] = {type: \"a\", keyslots: []}",
    ".tokens[\"1000\"] = {type: \"a\", keyslots: []}",
    ".keyslots |= with_entries(.key = \"32\") | .digests[\"0\"].keyslots = [\"32\"]",
    ".keyslots |= with_entries(.key = \"31\") | .digests[\"0\"].keyslots = [\"31\"]",
    ".digests |= with_entries(.key = \"7\")",
    ".digests |= with_entries(.key = \"8\")",
    ".digests |= with_entries(.key = \"31\")",
    ".digests |= with_entries(.key = \"33\")",
    ".segments |= with_entries(.key = \"1\") | .digests[\"0\"].segments = [\"1\"]",
    ".segments |= with_entries(.key = \"31\") | .digests[\"0\"].segments = [\"31\"]",
    ".segments |= with_entries(.key = \"40\") | .digests[\"0\"].segments = [\"40\"]",
    // slots
    "del(.keyslots[\"0\"].type)",
    ".keyslots[\"0\"].type = 1",
    ".keyslots[\"0\"].type = \"foo\"",
    ".keyslots[\"0\"].type = \"\"",
    "del(.keyslots[\"0\"].key_size)",
    ".keyslots[\"0\"].key_size = \"64\"",
    ".keyslots[\"0\"].key_size = 0",
    ".keyslots[\"0\"].key_size = -64",
    ".keyslots[\"0\"].key_size = 32",
    ".keyslots[\"0\"].key_size = 65",
    ".keyslots[\"0\"].key_size = 1000000",
    ".keyslots[\"0\"].key_size = 4294967296",
    ".keyslots[\"0\"].key_size = 64.0",
    ".keyslots[\"0\"].key_size = 64.5",
    ".keyslots[\"0\"].priority = 0",
    ".keyslots[\"0\"].priority = 1",
    ".keyslots[\"0\"].priority = 2",
    ".keyslots[\"0\"].priority = 3",
    ".keyslots[\"0\"].priority = -1",
    ".keyslots[\"0\"].priority = \"1\"",
    "del(.keyslots[\"0\"].area)",
    "del(.keyslots[\"0\"].area.type)",
    ".keyslots[\"0\"].area.type = \"foo\"",
    ".keyslots[\"0\"].area.type = \"none\"",
    "del(.keyslots[\"0\"].area.offset)",
    ".keyslots[\"0\"].area.offset = 32768",
    ".keyslots[\"0\"].area.offset = \"0\"",
    ".keyslots[\"0\"].area.offset = \"16384\"",
    ".keyslots[\"0\"].area.offset = \"32767\"",
    ".keyslots[\"0\"].area.offset = \"32769\"",
    ".keyslots[\"0\"].area.offset = \"33280\"",
    ".keyslots[\"0\"].area.offset = \"16777216\"",
    ".keyslots[\"0\"].area.offset = \"16700000\"",
    ".keyslots[\"0\"].area.offset = \"18446744073709551615\"",
    ".keyslots[\"0\"].area.offset = \"18446744073709551616\"",
    ".keyslots[\"0\"].area.offset = \"0x8000\"",
    ".keyslots[\"0\"].area.offset = \" 32768\"",
    ".keyslots[\"0\"].area.offset = \"32768 \"",
    ".keyslots[\"0\"].area.offset = \"+32768\"",
    ".keyslots[\"0\"].area.offset = \"-32768\"",
    ".keyslots[\"0\"].area.offset = \"032768\"",
    ".keyslots[\"0\"].area.offset = \"\"",
    "del(.keyslots[\"0\"].area.size)",
    ".keyslots[\"0\"].area.size = \"0\"",
    ".keyslots[\"0\"].area.size = \"4096\"",
    ".keyslots[\"0\"].area.size = \"255999\"",
    ".keyslots[\"0\"].area.size = \"256000\"",
    ".keyslots[\"0\"].area.size = \"16744448\"",
    ".keyslots[\"0\"].area.size = \"16744449\"",
    ".keyslots[\"0\"].area.size = \"18446744073709551615\"",
    "del(.keyslots[\"0\"].area.encryption)",
    ".keyslots[\"0\"].area.encryption = \"aes\"",
    ".keyslots[\"0\"].area.encryption = \"\"",
    ".keyslots[\"0\"].area.encryption = \"foo-xts-plain64\"",
    ".keyslots[\"0\"].area.encryption = \"aes-cbc-plain\"",
    ".keyslots[\"0\"].area.encryption = \"cipher_null-ecb\"",
    ".keyslots[\"0\"].area.encryption = 1",
    "del(.keyslots[\"0\"].area.key_size)",
    ".keyslots[\"0\"].area.key_size = 32",
    ".keyslots[\"0\"].area.key_size = 0",
    ".keyslots[\"0\"].area.key_size = 63",
    ".keyslots[\"0\"].area.key_size = \"64\"",
    "del(.keyslots[\"0\"].kdf)",
    "del(.keyslots[\"0\"].kdf.type)",
    ".keyslots[\"0\"].kdf.type = \"foo\"",
    ".keyslots[\"0\"].kdf.type = \"argon2id\"",
    "del(.keyslots[\"0\"].kdf.salt)",
    ".keyslots[\"0\"].kdf.salt = \"\"",
    ".keyslots[\"0\"].kdf.salt = \"!!\"",
    ".keyslots[\"0\"].kdf.salt = \"AAAA\"",
    "del(.keyslots[\"0\"].kdf.iterations)",
    ".keyslots[\"0\"].kdf.iterations = 0",
    ".keyslots[\"0\"].kdf.iterations = 1",
    ".keyslots[\"0\"].kdf.iterations = \"1000\"",
    "del(.keyslots[\"0\"].kdf.hash)",
    ".keyslots[\"0\"].kdf.hash = \"foo\"",
    ".keyslots[\"0\"].kdf.hash = \"md5\"",
    ".keyslots[\"0\"].kdf = {type: \"argon2id\", time: 4, memory: 32, cpus: 1, salt: \"AAAAAAAAAAAAAAAAAAAAAA==\"}",
    ".keyslots[\"0\"].kdf = {type: \"argon2id\", time: 4, memory: 32, cpus: 1}",
    ".keyslots[\"0\"].kdf = {type: \"argon2id\", time: 4, memory: 32, salt: \"AAAAAAAAAAAAAAAAAAAAAA==\"}",
    ".keyslots[\"0\"].kdf = {type: \"argon2id\", time: 0, memory: 32, cpus: 1, salt: \"AAAAAAAAAAAAAAAAAAAAAA==\"}",
    ".keyslots[\"0\"].kdf = {type: \"argon2id\", time: 4, memory: 1, cpus: 1, salt: \"AAAAAAAAAAAAAAAAAAAAAA==\"}",
    ".keyslots[\"0\"].kdf = {type: \"argon2i\", time: 1, memory: 4294967295, cpus: 1, salt: \"AAAAAAAAAAAAAAAAAAAAAA==\"}",
    ".keyslots[\"0\"].kdf = {type: \"argon2i\", time: 4, memory: 320, cpus: 9, salt: \"AAAAAAAAAAAAAAAAAAAAAA==\"}",
    "del(.keyslots[\"0\"].af)",
    ".keyslots[\"0\"].af.type = \"foo\"",
    "del(.keyslots[\"0\"].af.stripes)",
    ".keyslots[\"0\"].af.stripes = 1",
    ".keyslots[\"0\"].af.stripes = 4001",
    ".keyslots[\"0\"].af.stripes = \"4000\"",
    "del(.keyslots[\"0\"].af.hash)",
    ".keyslots[\"0\"].af.hash = \"foo\"",
    ".keyslots[\"0\"].af.hash = \"sha1\"",
    ".keyslots[\"1\"] = .keyslots[\"0\"]",
    ".keyslots[\"1\"] = (.keyslots[\"0\"] | .area.offset = \"290816\")",
    ".keyslots[\"1\"] = (.keyslots[\"0\"] | .area.offset = \"290816\") | .digests[\"0\"].keyslots = [\"0\", \"1\"]",
    ".keyslots[\"1\"] = (.keyslots[\"0\"] | .area.offset = \"290304\") | .digests[\"0\"].keyslots = [\"0\", \"1\"]",
    ".keyslots[\"1\"] = {type: \"foo\", key_size: 1, area: {type: \"x\", offset: \"290816\", size: \"4096\"}}",
    ".keyslots[\"1\"] = {type: \"foo\", key_size: 1, area: {type: \"x\", offset: \"290816\", size: \"4096\"}} | .digests[\"0\"].keyslots = [\"0\", \"1\"]",
    ".keyslots[\"1\"] = {type: \"foo\"}",
    ".keyslots[\"1\"] = {type: \"foo\", key_size: 1} | .digests[\"0\"].keyslots = [\"0\", \"1\"]",
    ".keyslots[\"1\"] = {type: \"reencrypt\", key_size: 1, mode: \"encrypt\", direction: \"backward\", area: {type: \"datashift\", offset: \"290816\", size: \"4096\", shift_size: \"16777216\"}}",
    ".keyslots[\"1\"] = {type: \"reencrypt\", key_size: 2, mode: \"encrypt\", direction: \"backward\", area: {type: \"none\", offset: \"290816\", size: \"4096\"}}",
    // digests
    "del(.digests[\"0\"].type)",
    ".digests[\"0\"].type = \"foo\"",
    "del(.digests[\"0\"].keyslots)",
    ".digests[\"0\"].keyslots = []",
    ".digests[\"0\"].keyslots = [0]",
    ".digests[\"0\"].keyslots = [\"1\"]",
    ".digests[\"0\"].keyslots = [\"0\", \"0\"]",
    ".digests[\"0\"].keyslots = \"0\"",
    ".digests[\"0\"].keyslots = [\"0\", \"5\"]",
    "del(.digests[\"0\"].segments)",
    ".digests[\"0\"].segments = []",
    ".digests[\"0\"].segments = [\"1\"]",
    ".digests[\"0\"].segments = [\"0\", \"0\"]",
    ".digests[\"1\"] = .digests[\"0\"]",
    ".digests[\"1\"] = (.digests[\"0\"] | .keyslots = [])",
    ".digests[\"1\"] = (.digests[\"0\"] | .keyslots = [] | .segments = [])",
    "del(.digests[\"0\"].salt)",
    ".digests[\"0\"].salt = \"!\"",
    ".digests[\"0\"].salt = \"\"",
    "del(.digests[\"0\"].digest)",
    ".digests[\"0\"].digest = \"\"",
    ".digests[\"0\"].digest = \"AAAA\"",
    ".digests[\"0\"].digest |= .[0:20]",
    "del(.digests[\"0\"].hash)",
    ".digests[\"0\"].hash = \"foo\"",
    "del(.digests[\"0\"].iterations)",
    ".digests[\"0\"].iterations = 0",
    ".digests[\"0\"].iterations = 999",
    ".digests[\"0\"].iterations = \"1000\"",
    // segments
    "del(.segments[\"0\"].type)",
    ".segments[\"0\"].type = \"foo\"",
    ".segments[\"0\"].type = \"linear\"",
    "del(.segments[\"0\"].offset)",
    ".segments[\"0\"].offset = \"0\"",
    ".segments[\"0\"].offset = \"4096\"",
    ".segments[\"0\"].offset = \"16776704\"",
    ".segments[\"0\"].offset = \"16777217\"",
    ".segments[\"0\"].offset = \"16777728\"",
    ".segments[\"0\"].offset = \"16781312\"",
    ".segments[\"0\"].offset = \"99999999999744\"",
    ".segments[\"0\"].offset = 16777216",
    "del(.segments[\"0\"].size)",
    ".segments[\"0\"].size = \"0\"",
    ".segments[\"0\"].size = \"100\"",
    ".segments[\"0\"].size = \"512\"",
    ".segments[\"0\"].size = \"4096\"",
    ".segments[\"0\"].size = \"99999999999744\"",
    ".segments[\"0\"].size = \"foo\"",
    ".segments[\"0\"].size = 4096",
    "del(.segments[\"0\"].iv_tweak)",
    ".segments[\"0\"].iv_tweak = \"8\"",
    ".segments[\"0\"].iv_tweak = \"512\"",
    ".segments[\"0\"].iv_tweak = \"40960\"",
    ".segments[\"0\"].iv_tweak = \"1\"",
    ".segments[\"0\"].iv_tweak = 0",
    "del(.segments[\"0\"].encryption)",
    ".segments[\"0\"].encryption = \"foo-bar\"",
    ".segments[\"0\"].encryption = \"aes\"",
    ".segments[\"0\"].encryption = \"aes-xts-plain64 0 0\"",
    ".segments[\"0\"].encryption = \"\"",
    ".segments[\"0\"].encryption = \"aes-xts-plain\"",
    ".segments[\"0\"].encryption = \"cipher_null-ecb\"",
    "del(.segments[\"0\"].sector_size)",
    ".segments[\"0\"].sector_size = 0",
    ".segments[\"0\"].sector_size = 256",
    ".segments[\"0\"].sector_size = 512",
    ".segments[\"0\"].sector_size = 1000",
    ".segments[\"0\"].sector_size = 1024",
    ".segments[\"0\"].sector_size = 8192",
    ".segments[\"0\"].sector_size = \"512\"",
    ".segments[\"0\"].flags = [\"foo\"]",
    ".segments[\"0\"].flags = [1]",
    ".segments[\"0\"].flags = \"x\"",
    ".segments[\"0\"].flags = [\"backup-final\"]",
    ".segments[\"0\"].flags = [\"in-reencryption\"]",
    ".segments[\"0\"].integrity = {}",
    ".segments[\"0\"].integrity = {type: \"aead\", journal_encryption: \"none\", journal_integrity: \"none\"}",
    ".segments[\"0\"].integrity = {type: \"hmac(sha256)\", journal_encryption: \"none\"}",
    ".segments[\"1\"] = .segments[\"0\"]",
    ".segments[\"1\"] = (.segments[\"0\"] | .offset = \"33554432\")",
    "(.segments[\"0\"].size = \"16777216\") | .segments[\"1\"] = (.segments[\"0\"] | .offset = \"33554432\" | .size = \"dynamic\")",
    "(.segments[\"0\"].size = \"16777216\") | .segments[\"1\"] = (.segments[\"0\"] | .offset = \"33554432\" | .size = \"dynamic\") | .digests[\"0\"].segments = [\"0\", \"1\"]",
    ".segments[\"1\"] = (.segments[\"0\"] | .flags = [\"backup-final\"])",
    // tokens
    ".tokens[\"0\"] = {}",
    ".tokens[\"0\"] = {type: \"a\"}",
    ".tokens[\"0\"] = {keyslots: []}",
    ".tokens[\"0\"] = {type: 1, keyslots: []}",
    ".tokens[\"0\"] = {type: \"\", keyslots: []}",
    ".tokens[\"0\"] = {type: \"a\", keyslots: [\"0\"]}",
    ".tokens[\"0\"] = {type: \"a\", keyslots: [0]}",
    ".tokens[\"0\"] = {type: \"a\", keyslots: [\"3\"]}",
    ".tokens[\"0\"] = {type: \"a\", keyslots: [\"0\", \"0\"]}",
    ".tokens[\"0\"] = {type: \"luks2-foo\", keyslots: []}",
    ".tokens[\"0\"] = {type: \"luks2-keyring\", keyslots: []}",
    ".tokens[\"0\"] = {type: \"luks2-keyring\", keyslots: [\"0\"], key_description: \"x\"}",
    ".tokens[\"0\"] = {type: \"luks2-keyring\", keyslots: [\"0\"], key_description: 1}",
    // config
    "del(.config.json_size)",
    ".config.json_size = 12288",
    ".config.json_size = \"0\"",
    ".config.json_size = \"16384\"",
    "del(.config.keyslots_size)",
    ".config.keyslots_size = 0",
    ".config.keyslots_size = \"0\"",
    ".config.keyslots_size = \"4096\"",
    ".config.keyslots_size = \"262144\"",
    ".config.keyslots_size = \"16744449\"",
    ".config.keyslots_size = \"16748544\"",
    ".config.keyslots_size = \"134217728\"",
    ".config.keyslots_size = \"18446744073709547520\"",
    ".config.flags = []",
    ".config.flags = [\"allow-discards\"]",
    ".config.flags = [\"foo\", \"allow-discards\"]",
    ".config.flags = [\"allow-discards\", \"allow-discards\"]",
    ".config.flags = [1]",
    ".config.flags = \"allow-discards\"",
    ".config.requirements = {}",
    ".config.requirements = []",
    ".config.requirements = {mandatory: []}",
    ".config.requirements = {mandatory: [\"foo\"]}",
    ".config.requirements = {mandatory: [1]}",
    ".config.requirements = {mandatory: \"x\"}",
    ".config.requirements = {optional: [\"foo\"]}",
    ".config.requirements = {mandatory: [\"offline-reencrypt\"]}",
    ".config.requirements = {mandatory: [\"online-reencrypt-v2\"]}",
    ".config.requirements = {mandatory: [\"opal\"]}",
    ".config.requirements = {mandatory: [\"inline-hw-tags\"]}",
];

/// Whether a header is taken, and what one gets with it: the results alone, without messages.
fn verdict(side: Side, file: &str) -> String {
    let steps = format!(
        "init {file}\nload LUKS2\nslots\nflags\nkey -1 @pass\nactivate_pass v -1 @pass 0\nsh dmsetup table v 2>/dev/null\n\
         deactivate_by_name v 0\nkey 0 @pass\ntoken 0"
    );
    let text = run(side, &steps);
    let lines = text
        .lines()
        .filter(|l| !l.starts_with("message") && !l.starts_with('>'));
    let lines: Vec<&str> = lines.skip(1).collect();
    if lines.first().is_some_and(|l| l.starts_with('E')) {
        return format!("refused, {}", lines[0]);
    }
    let result = |l: &&str| {
        if l.starts_with('E') {
            "fails".to_owned()
        } else {
            (*l).to_owned()
        }
    };
    lines[1..].iter().map(result).collect::<Vec<_>>().join("\n")
}

/// Which of the changed headers are refused by us, though libcryptsetup takes them. It never writes any of these.
const STRICTER: &[&str] = &[
    // Names that are no numbers, and numbers that libcryptsetup does not look at when it searches for room
    ".tokens[\"01\"] = {type: \"a\", keyslots: []}",
    ".tokens[\"\"] = {type: \"a\", keyslots: []}",
    ".keyslots |= with_entries(.key = \"32\") | .digests[\"0\"].keyslots = [\"32\"]",
    // It would read what is behind the area of the slot.
    ".keyslots[\"0\"].key_size = 65",
    ".keyslots[\"0\"].key_size = 1000000",
    ".keyslots[\"0\"].area.size = \"4096\"",
    ".keyslots[\"0\"].area.size = \"255999\"",
    // It uses 4000 whatever the header says.
    ".keyslots[\"0\"].af.stripes = 1",
    ".keyslots[\"0\"].af.stripes = 4001",
    // It opens the volume although the digest cannot be calculated or compared.
    ".digests[\"0\"].salt = \"\"",
    "del(.digests[\"0\"].digest)",
    ".digests[\"0\"].digest = \"\"",
    ".digests[\"0\"].digest = \"AAAA\"",
    ".digests[\"0\"].digest |= .[0:20]",
    ".digests[\"0\"].hash = \"foo\"",
    ".digests[\"0\"].iterations = \"1000\"",
    // A volume that is not encrypted is none.
    ".segments[\"0\"].type = \"foo\"",
    ".segments[\"0\"].type = \"linear\"",
];

/// Compares verdicts. What we refuse has to be in the list, and nothing may be in there that is not needed.
fn compare_verdicts(name: &str, cases: impl Iterator<Item = (String, String)>, stricter: &[&str]) {
    let (mut same, mut refused, mut strict, mut bad) = (0, 0, 0, Vec::new());
    for (what, prepare) in cases {
        let [library, ours] = SIDES.map(|side| {
            sh(&prepare);
            verdict(side, "test")
        });
        let known = stricter.contains(&what.as_str());
        if library == ours && !known {
            same += 1;
            refused += usize::from(ours.starts_with("refused"));
            continue;
        }
        // Nothing that fails with libcryptsetup may work with us.
        // What the kernel has got is only there when it has worked.
        let results = |s: &str| {
            let lines = s.lines().filter(|l| !l.starts_with("0 "));
            lines.map(str::to_owned).collect::<Vec<_>>()
        };
        let (l, o) = (results(&library), results(&ours));
        let less = library != ours
            && (ours.starts_with("refused")
                || l.len() == o.len() && l.iter().zip(&o).all(|(l, o)| l == o || o == "fails"));
        if known && less {
            strict += 1;
            continue;
        }
        println!(
            "{} {what}\nC {}\nR {}",
            if less { "STRICTER" } else { "---" },
            library.replace('\n', "\nC "),
            ours.replace('\n', "\nR ")
        );
        bad.push(what);
    }
    println!(
        "{name}: {} compared, {same} the same, {refused} of them refused by both, {strict} on purpose not opened by us",
        same + strict + bad.len()
    );
    assert!(bad.is_empty(), "{} are not as expected", bad.len());
}

#[test]
#[ignore = "wants root in a virtual machine"]
fn luks2_metadata() {
    need_vm();
    directory();
    sh(&format!(
        "printf passphrase > pass; truncate -s 48M good; cryptsetup {QUICK} --uuid {LUKS_UUID} --sector-size 512 luksFormat good pass"
    ));
    let cases = FORGERIES.iter().enumerate().map(|(i, jq)| {
        let file = format!("bad{}", i % 2);
        forge("good", &file, jq);
        ((*jq).to_owned(), format!("cp {file} test"))
    });
    compare_verdicts("luks2_metadata", cases, STRICTER);
}

/// New volumes and slots: both write the same, and each understands what the other has written.
#[test]
#[ignore = "wants root in a virtual machine"]
fn luks2_format() {
    need_vm();
    directory();
    let mut t = Tally::default();
    sh(
        "printf passphrase > pass; printf other > other; head -c 64 /dev/urandom > key64; head -c 32 /dev/urandom > key32; truncate -s 48M disk; truncate -s 4M small",
    );
    let d = sh("losetup --show -f disk");
    let small = sh("losetup --show -f small");
    let clean = format!("dd if=/dev/zero of={d} bs=1M count=48 2>/dev/null; sync");
    let quick = "pbkdf pbkdf2 sha256 0 1000 0 0 2";
    let dump_d = dump(&d);
    // What is written, down to the last field, and what can be done with it
    let format = |cipher: &str, key: &str, rest: &str, before: &str| {
        format!(
            "init {d}\n{quick}\n{before}\nformat {cipher} {LUKS_UUID} {key} {rest}\ninfo\nslots\nkey -1 -\nkey -1 @other\nadd -1 {key} @pass\n\
             add 5 {key} @other\n{dump_d}\nactivate_pass v -1 @pass 0\nsh dmsetup table --showkeys v\ndeactivate v 0\nactivate_own v 64 0\n\
             sh dmsetup table --showkeys v\ndeactivate v 0\ninfo"
        )
    };
    for (cipher, key, rest, before) in [
        ("aes xts-plain64", "@key64", "512 - -", ""),
        ("aes xts-plain64", "@key64", "4096 label subsystem", ""),
        ("aes xts-plain64", "@key32", "0 label -", ""),
        ("aes cbc-essiv:sha256", "@key32", "512 - -", ""),
        ("serpent xts-plain64", "@key64", "512 - -", ""),
        ("aes xts-random", "@key64", "512 - -", ""),
        ("cipher_null ecb", "@key32", "512 - -", ""),
        (
            "aes xts-plain64",
            "@key64",
            "512 - -",
            "metadata_size 4194304 0",
        ),
        (
            "aes xts-plain64",
            "@key64",
            "512 - -",
            "metadata_size 65536 1048576",
        ),
        (
            "aes xts-plain64",
            "@key64",
            "512 - -",
            "metadata_size 0 1048576",
        ),
        (
            "aes xts-plain64",
            "@key64",
            "512 - -",
            "metadata_size 32768 0",
        ),
        (
            "aes xts-plain64",
            "@key64",
            "512 - -",
            "metadata_size 1048576 0",
        ),
        (
            "aes xts-plain64",
            "@key64",
            "512 - -",
            "metadata_size 1000 0\nmetadata_size 0 1000\nmetadata_size 0 999999999488\nmetadata_size 8192 0",
        ),
        ("aes xts-plain64", "@key64", "512 - -", "data_offset 8192"),
        ("aes xts-plain64", "@key64", "512 - -", "data_offset 65536"),
        (
            "aes xts-plain64",
            "@key64",
            "512 - -",
            "data_offset 1\ndata_offset 0",
        ),
        ("aes xts-plain64", "@key64", "512 - -", "data_offset 64"),
        (
            "aes xts-plain64",
            "@key64",
            "512 - -",
            "data_offset 8192\nmetadata_size 65536 8388608",
        ),
        ("aes xts-plain64", "@key64", "512 - -", "keyring 0"),
        ("aes xts-plain64", "@key64", "513 - -", ""),
        ("aes xts-plain64", "@key64", "8192 - -", ""),
        ("aes xts-plain64", "hex:0011", "512 - -", ""),
        ("aes foo", "@key64", "512 - -", ""),
        ("foo xts-plain64", "@key64", "512 - -", ""),
        (
            "aes xts-plain64",
            "@key64",
            &format!("512 {} -", "x".repeat(47)),
            "",
        ),
        (
            "aes xts-plain64",
            "@key64",
            &format!("512 {} -", "x".repeat(48)),
            "",
        ),
    ] {
        t.steps(
            &format!("format {cipher} {key} {rest} {before}"),
            &clean,
            &format(cipher, key, rest, before),
        );
    }
    let begin = format!(
        "init {d}\n{quick}\nformat aes xts-plain64 {LUKS_UUID} @key64 512 - -\nadd -1 @key64 @pass"
    );
    let json = r#"{"type":"foo","keyslots":["0"],"x":[1,2.5,"a/b","\u00fc",null,true,18446744073709551615,-3]}"#;
    for (what, steps) in [
        (
            "slots",
            "add 0 @key64 @pass\nadd 32 @key64 @pass\nadd -5 @key64 @pass\nadd 31 @key64 @other\nslots\nadd 3 @key32 @pass\nadd 3 @pass @pass\nadd_own 64 @other\nadd_own 32 @other\nslots\ndestroy 0\ndestroy 0\ndestroy 9\ndestroy 32\ndestroy -1\nslots\nkey -1 @pass\nkey -1 @other\nadd -1 @key64 @pass\nadd -1 @key64 @pass\nslots",
        ),
        (
            "the last slot",
            "destroy 0\nslots\nkey -1 @pass\nactivate_pass v -1 @pass 0\nactivate_key v @key64 0\ndeactivate v 0\nadd -1 @key64 @pass\nkey 0 @pass",
        ),
        (
            "slots until there is no room",
            &"add -1 @key64 @pass\n".repeat(33),
        ),
        (
            "parameters",
            "pbkdf argon2id sha256 0 4 32 1 2\nadd -1 @key64 @pass\npbkdf argon2i sha512 0 5 1000 2 2\nadd -1 @key64 @pass\nminimal_pbkdf\nadd -1 @key64 @pass\npbkdf pbkdf2 sha1 0 1234 0 0 2\nadd -1 @key64 @pass\nkey 1 @pass\nkey 2 @pass\nkey 3 @pass\nkey 4 @pass",
        ),
        (
            "parameters that are refused",
            "pbkdf pbkdf2 sha256 0 999 0 0 2\npbkdf pbkdf2 sha256 0 0 0 0 2\npbkdf foo sha256 0 1000 0 0 2\npbkdf argon2id sha256 0 3 32 1 2\npbkdf argon2id sha256 0 4 31 1 2\npbkdf argon2id sha256 0 4 32 0 2\npbkdf argon2id sha256 0 4 9999999 1 2\npbkdf pbkdf2 foo 0 1000 0 0 2\npbkdf argon2id foo 0 4 32 1 2\npbkdf argon2id sha256 0 0 0 0 2\ndefault_pbkdf foo",
        ),
        (
            "tokens",
            &format!(
                "set_token -1 {json}\ntoken 0\nset_token -1 {{\"type\":\"bar\",\"keyslots\":[]}}\nset_token 5 {{\"type\":\"bar\",\"keyslots\":[]}}\nset_token 5 {{\"type\":\"baz\",\"keyslots\":[\"0\"]}}\ntoken 5\ntoken 1\ntoken 2\ntoken 32\ntoken -1\nset_token 0 -\nset_token 0 -\nset_token 9 -\nset_token -1 -\nset_token 32 -\ntoken 0\ndestroy 0\ntoken 5"
            ),
        ),
        (
            "tokens that are refused",
            "set_token -1 {}\nset_token -1 []\nset_token -1 x\nset_token -1 {\"type\":\"a\"}\nset_token -1 {\"type\":\"\",\"keyslots\":[]}\nset_token -1 {\"type\":\"a\",\"keyslots\":[\"1\"]}\nset_token -1 {\"type\":\"a\",\"keyslots\":[0]}\nset_token -1 {\"type\":\"luks2-foo\",\"keyslots\":[]}\nset_token -1 {\"type\":\"luks2-keyring\",\"keyslots\":[]}\nset_token -1 {\"type\":\"luks2-keyring\",\"key_description\":\"x\",\"keyslots\":[\"0\"]}\nset_token 32 {\"type\":\"a\",\"keyslots\":[]}\nset_token -7 {\"type\":\"a\",\"keyslots\":[]}",
        ),
        (
            "tokens until there is no room",
            &format!(
                "set_token 0 {{\"type\":\"{0}\",\"keyslots\":[]}}\nset_token 1 {{\"type\":\"{0}\",\"keyslots\":[]}}\nset_token 2 {{\"type\":\"{0}\",\"keyslots\":[]}}\nslots",
                "x".repeat(4000)
            ),
        ),
        (
            "33 tokens",
            &"set_token -1 {\"type\":\"bar\",\"keyslots\":[]}\n".repeat(33),
        ),
        (
            "formatted twice",
            &format!("format aes xts-plain64 {LUKS_UUID} @key64 512 - -\ninfo\nload LUKS2\ninfo"),
        ),
        (
            "used by somebody else in between",
            &format!(
                "sh cryptsetup luksAddKey {QUICK} --key-file pass {d} other\nadd -1 @key64 @pass\ndestroy 0\nslots\nload LUKS2\nslots\ndestroy 0\nslots"
            ),
        ),
        (
            "flags",
            "flags\nset_flags 8\nset_flags 0x3000008\nflags\nset_flags 0\nflags",
        ),
    ] {
        t.steps(what, &clean, &format!("{begin}\n{steps}\n{dump_d}"));
    }
    for (what, steps) in [
        (
            "too small",
            format!(
                "init {small}\n{quick}\nformat aes xts-plain64 {LUKS_UUID} @key64 512 - -\ninfo\n{}",
                dump(&small)
            ),
        ),
        (
            "too small for more than the header",
            format!(
                "init {small}\n{quick}\ndata_offset 8192\nformat aes xts-plain64 {LUKS_UUID} @key64 512 - -\ninfo"
            ),
        ),
        (
            "a small one",
            format!(
                "init {small}\n{quick}\nmetadata_size 0 262144\ndata_offset 1024\nformat aes xts-plain64 {LUKS_UUID} @key64 512 - -\nadd -1 @key64 @pass\nadd -1 @key64 @pass\n{}",
                dump(&small)
            ),
        ),
        (
            "a file",
            format!(
                "init file\n{quick}\nformat aes xts-plain64 {LUKS_UUID} @key64 0 - -\nadd -1 @key64 @pass\n{}\nactivate_pass v -1 @pass 0\nsh dmsetup table v; losetup -ln -O BACK-FILE,AUTOCLEAR,LOG-SEC,RO | sort\ndeactivate v 0",
                dump("file")
            ),
        ),
        (
            "a bad UUID",
            format!("init {d}\n{quick}\nformat aes xts-plain64 foo @key64 512 - -\ninfo"),
        ),
        (
            "in use",
            format!(
                "init {d}\n{quick}\nsh dmsetup create w --table '0 8 linear {d} 0'\nformat aes xts-plain64 {LUKS_UUID} @key64 512 - -\nsh dmsetup remove w"
            ),
        ),
        // As systemd-repart does it
        (
            "a header of its own",
            format!(
                "sh truncate -s 4096 header; dd if=/dev/zero of=header bs=1M count=1 2>/dev/null\ninit header\n{quick}\ndata_offset 32768\nformat_new {LUKS_UUID} 64 512 label {d} -\ninfo\nadd_own 64 @pass\n{}\nset_flags 8\nset_token -1 {json}\n{}",
                dump("header"),
                dump("header")
            ),
        ),
        (
            "a header of its own, without an offset",
            format!(
                "sh truncate -s 0 header; truncate -s 4096 header\ninit header\n{quick}\nformat_new {LUKS_UUID} 64 4096 label {d} -\ninfo\nadd_own 64 @pass\n{}\nactivate_own v 64 0x18\nsh dmsetup table v\ndeactivate v 0",
                dump("header")
            ),
        ),
        (
            "a new key",
            format!(
                "init {d}\n{quick}\nformat_new {LUKS_UUID} 64 4096 label - -\nminimal_pbkdf\ninfo\nadd_own 64 @pass\nactivate_own v 64 0x18\nsh dmsetup table v; udevadm info -q property /dev/mapper/v | grep ^DM_\ndeactivate v 2\n{}",
                dump(&d)
            ),
        ),
    ] {
        t.steps(
            what,
            "truncate -s 0 file; truncate -s 48M file",
            &steps.replace("key -1 -", ""),
        );
    }
    for integrity in ["hmac(sha256)", "hmac(sha512)", "foo"] {
        t.steps(&format!("tags {integrity}"), &clean, &format!(
            "init {d}\n{quick}\nformat_new {LUKS_UUID} {} 4096 label - {integrity}\ninfo\nadd_own {0} @pass\n{dump_d}\nactivate_own v {0} 0x10\nwipe /dev/mapper/v 1048576\n\
             sh dmsetup table; dmsetup status; sha256sum </dev/mapper/v; dmsetup status v_dif\ndeactivate v 0\nsh dmsetup ls",
            if integrity.contains("512") { 128 } else { 96 }
        ));
    }
    // Made by one, used by the other
    for maker in SIDES {
        sh(&clean);
        let made = run(
            maker,
            &format!(
                "{begin}\nadd 7 @key64 @other\nset_token 3 {json}\nset_flags 8\nactivate_pass v 0 @pass 0\nsh head -c 1M /dev/urandom | tee random >/dev/mapper/v; sync\ndeactivate v 0"
            ),
        );
        assert!(!made.contains("\nE"), "{made}");
        let fsck = sh(&format!(
            "cryptsetup luksDump {d} >/dev/null && cryptsetup open --test-passphrase --key-file other --key-slot 7 {d} && echo fine"
        ));
        assert_eq!(fsck, "fine");
        t.steps(&format!("made by {maker:?}"), "true", &format!(
            "init {d}\nload LUKS2\ninfo\nslots\nflags\ntoken 3\nkey 0 @pass\nkey 7 @other\nactivate_pass v -1 @other 0\n{STATE}\nsh head -c 1M /dev/mapper/v | cmp - random\n\
             deactivate v 0"
        ));
    }
    t.finish("luks2_format");
}

/// Images that cryptsetup tests itself with, and copies of the header damaged in every way
#[test]
#[ignore = "wants root in a virtual machine, and the images of cryptsetup in $CRYPTSETUP_IMAGES"]
fn luks2_images() {
    need_vm();
    let dir = images("luks-images");
    directory();
    let mut t = Tally::default();
    // Passwords as in cryptsetup's tests, where one is known
    let files = sh(&format!(
        "find {dir} -type f -size +3 ! -name '*.BEK' ! -name README ! -name '*.conf' | grep -E 'luks2|l2_|mda|test_image|hdr|header|LUKS-|blkid' | sort"
    ));
    for file in files.lines() {
        let name = file.rsplit('/').next().unwrap();
        t.steps(name, &format!("cp {file} image; chmod u+w image; truncate -s '>20M' image"), "init image\nload LUKS2\ninfo\nslots\nflags\ntoken 0\ntoken 1\ntoken 6\nkey -1 aaa\nkey -1 aaablabl\n\
             key -1 93R4P4pIqAH8\nactivate_pass - -1 93R4P4pIqAH8 0\nactivate_pass v -1 93R4P4pIqAH8 0\nsh dmsetup remove v 2>/dev/null || true\nactivate_pass v -1 aaa 0\nsh dmsetup table v; dmsetup remove v; sha256sum < image\nset_token -1 {\"type\":\"a\",\"keyslots\":[]}\nset_flags 8\nflags\ntoken 0\ntoken 1\ntoken 2");
    }
    sh(&format!(
        "printf passphrase > pass; truncate -s 48M good; cryptsetup {QUICK} --uuid {LUKS_UUID} luksFormat good pass; cp good newer; \
         echo '{{\"type\":\"a\",\"keyslots\":[]}}' | cryptsetup token import newer; cp good shorter; cryptsetup luksKillSlot -q shorter 0"
    ));
    let zero = |offset: usize, size: usize| {
        format!(
            "dd if=/dev/zero of=test bs=512 seek={offset} count={size} conv=notrunc 2>/dev/null"
        )
    };
    let put = |bytes: &str, at: usize| {
        format!("printf '{bytes}' | dd of=test bs=1 seek={at} conv=notrunc 2>/dev/null")
    };
    let copy = |from: &str, which: usize| {
        format!(
            "dd if={from} of=test bs=16384 skip={which} seek={which} count=1 conv=notrunc 2>/dev/null"
        )
    };
    for (what, damage) in [
        ("nothing", "true".to_owned()),
        ("first gone", zero(0, 1)),
        ("first JSON gone", zero(8, 24)),
        ("second gone", zero(32, 1)),
        ("second JSON gone", zero(40, 24)),
        ("both gone", zero(0, 64)),
        (
            "first damaged, second gone",
            format!("{}; {}", put("x", 5000), zero(32, 1)),
        ),
        ("first older", format!("cp newer test; {}", copy("good", 0))),
        (
            "second older",
            format!("cp newer test; {}", copy("good", 1)),
        ),
        ("another version", put("\\001", 7)),
        (
            "another version in both",
            format!("{}; {}", put("\\003", 7), put("\\003", 16384 + 7)),
        ),
        ("another place", put("\\001", 262)),
        (
            "moved",
            "dd if=good of=test bs=4096 seek=1 count=8 conv=notrunc 2>/dev/null".to_owned(),
        ),
        // Something else that was made on the device, but has left the second copy alone
        (
            "a disk label",
            format!(
                "echo label: dos | sfdisk -q --force --wipe never test; {}",
                copy("good", 1)
            ),
        ),
        (
            "another disk label",
            format!(
                "echo label: gpt | sfdisk -q --force --wipe never test; {}",
                copy("good", 1)
            ),
        ),
        ("swap", format!("mkswap -q test; {}", copy("good", 1))),
        ("ext4", format!("mkfs.ext4 -q -F test; {}", copy("good", 1))),
        (
            "XFS",
            format!(
                "truncate -s 400M test; mkfs.xfs -q -f test; {}",
                copy("good", 1)
            ),
        ),
        (
            "Btrfs",
            format!(
                "truncate -s 200M test; mkfs.btrfs -q -f test; {}",
                copy("good", 1)
            ),
        ),
        (
            "FAT",
            format!("mkfs.vfat test >/dev/null; {}", copy("good", 1)),
        ),
        (
            "LUKS1",
            format!(
                "cryptsetup {QUICK} --type luks1 luksFormat test pass; {}",
                copy("good", 1)
            ),
        ),
        ("cut off", "truncate -s 20000 test".to_owned()),
        ("cut off in the slots", "truncate -s 100000 test".to_owned()),
        ("only the first half", "truncate -s 16384 test".to_owned()),
    ] {
        // What is repaired gets a new salt, so only whether something was changed is compared.
        t.steps(what, &format!("cp good test; {damage}; cp test before; sync"), "init test\nload LUKS2\ninfo\nslots\nkey -1 @pass\nsh cmp test before >/dev/null && echo untouched || echo changed; cmp <(head -c 104 test; \
             tail -c +4097 test | head -c 12288) <(head -c 104 good; tail -c +4097 good | head -c 12288) >/dev/null && echo like the good one\nload LUKS2\ninfo");
    }
    t.finish("luks2_images");
}

/// Tokens whose plugin does as it is told: what is tried, in which order, and what comes of it
#[test]
#[ignore = "wants root in a virtual machine, and compare/token-plugin.c in $SYSTEMD_CRYPTSETUP_TOKEN_PATH as mock and mocka"]
fn luks2_tokens() {
    need_vm();
    let plugins = std::env::var("CRYPTSETUP_TOKEN_PLUGINS");
    let plugins = plugins.expect("compare/token-plugin.c, compiled, see docs/TESTING.md");
    // The libcryptsetup of nixpkgs has a patch and looks for plugins where libraries are. The program must not find them, or it would refuse the tokens
    // that they do not like.
    let libraries = std::env::var("LD_LIBRARY_PATH")
        .map_or_else(|_e| plugins.clone(), |l| format!("{l}:{plugins}"));
    // SAFETY: no other thread of this program looks at its environment.
    unsafe {
        std::env::set_var("SYSTEMD_CRYPTSETUP_TOKEN_PATH", plugins);
        std::env::set_var("LD_LIBRARY_PATH", libraries);
    }
    directory();
    let mut t = Tally::default();
    sh(&format!(
        "printf passphrase > pass; printf other > other; printf third > third; truncate -s 40M good; cryptsetup {QUICK} --uuid {LUKS_UUID} luksFormat good pass; \
         cryptsetup {QUICK} luksAddKey --key-file pass good other; cryptsetup {QUICK} luksAddKey --unbound --key-size 256 good third"
    ));
    let token = |kind: &str, slots: &str, more: &str| {
        format!(r#"{{"type":"{kind}","keyslots":[{slots}]{more}}}"#)
    };
    let (zero, one, both, two) = (r#""0""#, r#""1""#, r#""0","1""#, r#""2""#);
    let (pass, other) = (r#","pass":"passphrase""#, r#","pass":"other""#);
    let pin = format!(r#","pin":"1234"{pass}"#);
    let result = |r: i32| format!(r#","result":"{r}""#);
    let mut cases: Vec<(String, Vec<String>)> = vec![
        ("one".into(), vec![token("mock", zero, pass)]),
        ("for another slot".into(), vec![token("mock", one, pass)]),
        ("for both slots".into(), vec![token("mock", both, other)]),
        ("for no slot".into(), vec![token("mock", "", pass)]),
        (
            "for an unbound slot".into(),
            vec![token("mock", two, r#","pass":"third""#)],
        ),
        ("with a PIN".into(), vec![token("mock", zero, &pin)]),
        ("no plugin".into(), vec![token("nosuch", zero, pass)]),
        (
            "not valid".into(),
            vec![token("mock", zero, &format!(r#","invalid":1{pass}"#))],
        ),
        (
            "no plugin, then one".into(),
            vec![token("nosuch", zero, pass), token("mock", zero, pass)],
        ),
        (
            "wrong, then right".into(),
            vec![token("mock", zero, other), token("mock", zero, pass)],
        ),
        (
            "two types".into(),
            vec![token("mocka", zero, pass), token("mock", one, other)],
        ),
        (
            "a PIN, then none".into(),
            vec![token("mock", zero, &pin), token("mock", one, other)],
        ),
        (
            "a PIN, then wrong".into(),
            vec![token("mock", zero, &pin), token("mock", one, pass)],
        ),
        (
            "a type of cryptsetup".into(),
            vec![
                token("luks2-keyring", zero, r#","key_description":"nosuch:key""#),
                token("mock", one, pass),
            ],
        ),
    ];
    for r in [libc::EAGAIN, libc::ENOANO, libc::EPERM] {
        cases.push((
            format!("wrong, then {r}"),
            vec![token("mock", zero, other), token("mock", one, &result(-r))],
        ));
        cases.push((
            format!("{r}, then wrong"),
            vec![token("mock", zero, &result(-r)), token("mock", one, pass)],
        ));
    }
    let errors = [
        libc::ENOENT,
        libc::EPERM,
        libc::EAGAIN,
        libc::ENOANO,
        libc::EINVAL,
        libc::EIO,
        libc::ENODEV,
        libc::EACCES,
    ];
    for a in errors {
        cases.push((
            format!("returns {a}"),
            vec![token("mock", zero, &result(-a))],
        ));
        for b in errors {
            cases.push((
                format!("returns {a}, then {b}"),
                vec![
                    token("mock", zero, &result(-a)),
                    token("mock", one, &result(-b)),
                ],
            ));
        }
        cases.push((
            format!("returns {a}, then right"),
            vec![token("mock", zero, &result(-a)), token("mock", one, other)],
        ));
    }
    for (what, tokens) in cases {
        let add: Vec<String> = tokens
            .iter()
            .map(|t| format!("echo '{t}' | env -u LD_LIBRARY_PATH cryptsetup token import test"))
            .collect();
        for (kind, pin) in [("mock", "-"), ("-", "-"), ("mock", "1234"), ("-", "9999")] {
            if what.starts_with("returns") && (kind, pin) != ("-", "-") {
                continue;
            }
            t.steps(&format!("{what}, type {kind}, PIN {pin}"), &format!("cp good test; {}", add.join("; ")), &format!(
                "init test\nload LUKS2\ntoken_status\nactivate_token v {kind} {pin} 0\nsh dmsetup table v 2>/dev/null; dmsetup remove v 2>/dev/null"
            ));
        }
    }
    for priority in ["prefer", "ignore"] {
        t.steps(&format!("priority {priority}"), &format!("cp good test; cryptsetup config --priority {priority} --key-slot 1 test; echo '{}' | env -u LD_LIBRARY_PATH cryptsetup token import test; \
             echo '{}' | env -u LD_LIBRARY_PATH cryptsetup token import test", token("mock", zero, pass), token("mock", one, other)),
            "init test\nload LUKS2\nactivate_token v - - 0\nactivate_token v - - 0\ndeactivate v 0");
    }
    t.finish("luks2_tokens");
}
