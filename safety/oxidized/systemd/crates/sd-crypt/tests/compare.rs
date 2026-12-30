//! The crate and libcryptsetup, given the same to do. Both have to say the same, set up the same tables, and understand what the
//! other one has written.
//!
//! These tests are ignored since they need `libcryptsetup.so.12` where `dlopen()` finds it, and most of them root in a virtual machine
//! with `dmsetup`, `cryptsetup`, `veritysetup` and `integritysetup`: docs/TESTING.md. Each side runs in a process of its own, which is this
//! program again.

#![cfg(not(cryptsetup_in_rust))]

#[path = "compare/harness.rs"]
mod harness;

use harness::*;

mod with_library {
    use sd_shared::cryptsetup_util::*;
    include!("compare/steps.rs");
    fn more_steps(_cd: &CryptDevice, _f: &[&str]) -> bool {
        false
    }
}

mod with_crate {
    use sd_crypt::*;
    include!("compare/steps.rs");
    fn more_steps(_cd: &CryptDevice, _f: &[&str]) -> bool {
        false
    }
}

/// Not a test: the process that [`run()`] starts.
#[test]
#[ignore = "started by the others"]
fn child() {
    let Ok(steps) = std::env::var("STEPS") else {
        return;
    };
    sd_basic::log::log_setup();
    match std::env::var("SIDE").unwrap().as_str() {
        "Library" => with_library::run(&steps),
        _ => with_crate::run(&steps),
    }
}

#[test]
#[ignore = "wants root in a virtual machine"]
fn verity() {
    need_vm();
    directory();
    let mut t = Tally::default();
    sh("head -c 4M /dev/urandom > data; truncate -s 1M hash fec; truncate -s 1M small");
    let l = loops(&["data", "hash", "fec", "small"]);
    let [d, h, f, small] = [0, 1, 2, 3].map(|i| l[i].as_str());
    const UUID: &str = "0d318174-56b0-4d6e-a324-ac1e7e7d235d";
    let root = |options: &str| {
        sh(&format!(
            "veritysetup format {options} --uuid {UUID} {d} {h} | sed -n 's/^Root hash:[ \t]*//p'"
        ))
    };

    // Every flag that systemd-veritysetup has an option for, alone and with all that go with it
    let r = root("--salt aabb");
    let flags: [u32; 9] = [
        1,
        1 | 1 << 8,
        1 | 1 << 9,
        1 | 1 << 10,
        1 | 1 << 15,
        1 | 1 << 23,
        1 | 1 << 8 | 1 << 10 | 1 << 15,
        0,
        1 | 1 << 4,
    ];
    for flags in flags {
        t.steps(
            &format!("flags {flags:#x}"),
            "true",
            &format!(
                "init {h}\nload_verity 0 - 0 0\nset_data {d}\ninfo\nactive v\nactivate_key v hex:{r} {flags}\n{STATE}\nactive v\n\
                 key -1 -\nhas_signature\ndeactivate v 0\nactive v\nsh ls /dev/mapper"
            ),
        );
    }
    // What each of them has made is understood by the other one.
    for options in [
        "--salt -",
        "--hash sha512",
        "--hash sha1 --salt 00",
        "--data-block-size 1024 --hash-block-size 1024",
        "--data-block-size 4096 --hash-block-size 1024",
        "--format 0",
        "--data-blocks 100",
        "--data-blocks 1",
        "--hash-offset 8192",
    ] {
        let r = root(options);
        let offset = if options.contains("offset") { 8192 } else { 0 };
        t.steps(
            options,
            "true",
            &format!(
                "init_data {h} {d}\nload_verity {offset} - 0 0\ninfo\nactivate_key v hex:{r} 1\n{STATE}\ndrop\ninit_by_name v\ninfo\n\
                 has_signature\nkey -1 -\ndeactivate v 0"
            ),
        );
    }
    let r = root(&format!("--fec-device {f} --fec-roots 4"));
    for (fec, offset, roots) in [
        (f, 0, 4),
        (f, 0, 1),
        (f, 0, 99),
        (f, 4096, 2),
        ("/dev/nosuch", 0, 2),
    ] {
        t.steps(
            &format!("error correction {fec} {offset} {roots}"),
            "true",
            &format!(
                "init_data {h} {d}\nload_verity 0 {fec} {offset} {roots}\nactivate_key v hex:{r} 1\n{STATE}\ndrop\ninit_by_name v\ninfo\n\
                 deactivate v 0"
            ),
        );
    }
    // On files, for which both make loop devices
    let r = root("--salt aabb");
    t.steps(
        "files",
        "true",
        &format!(
            "init hash\nload_verity 0 - 0 0\nset_data data\ninfo\nactivate_key v hex:{r} 1\ninfo\nsh dmsetup status v; losetup -ln -O \
             BACK-FILE,AUTOCLEAR,LOG-SEC,RO | sort\ndrop\nsh losetup -ln -O BACK-FILE,AUTOCLEAR,LOG-SEC,RO | sort\ndeactivate_by_name v 0\n\
             sh losetup -ln -O BACK-FILE | sort"
        ),
    );
    let r = sh(
        "head -c 122880 /dev/urandom > one; truncate -s 2M one; veritysetup format one one --fec-device one --data-blocks 30 --hash-offset 163840 \
         --fec-offset 409600 | sed -n 's/^Root hash:[[:space:]]*//p'",
    );
    t.steps(
        "all in one file",
        "true",
        &format!(
            "init one\nload_verity 163840 one 409600 2\nset_data one\ninfo\nactivate_key v hex:{r} 1\nsh dmsetup table v | sed 's/7:[0-9]*/7:n/g'; \
             losetup -ln -O BACK-FILE | sort\ndrop\ndeactivate_by_name v 0"
        ),
    );
    // Without a superblock
    for (options, without) in [
        (
            "--no-superblock --hash sha512 --format 0 --data-block-size 1024 --hash-block-size 2048 --data-blocks 100 --hash-offset 4096",
            format!("4096 sha512 {d} hex:aabb 0 1024 2048 100 -"),
        ),
        (
            "--no-superblock",
            format!("0 - {d} hex:aabb 1 4096 4096 0 {UUID}"),
        ),
        (
            "--no-superblock",
            format!("0 sha256 {d} hex:aabb 1 4096 4096 9999999 -"),
        ),
        (
            "--no-superblock",
            format!("0 sha256 {d} hex:aabb 2 4096 4096 0 -"),
        ),
        (
            "--no-superblock",
            format!("0 foo {d} hex:aabb 1 4096 4096 0 -"),
        ),
        (
            "--no-superblock",
            format!("0 sha256 {d} hex:aabb 1 4096 100 0 -"),
        ),
        (
            "--no-superblock",
            format!("0 sha256 {d} hex:aabb 1 4096 1048576 0 -"),
        ),
        (
            "--no-superblock",
            format!("100 sha256 {d} hex:aabb 1 4096 4096 0 -"),
        ),
        (
            "--no-superblock",
            format!("0 sha256 /dev/nosuch hex:aabb 1 4096 4096 0 -"),
        ),
        (
            "--no-superblock",
            format!("0 sha256 {d} hex:aabb 1 4096 4096 0 nouuid"),
        ),
        (
            "--no-superblock",
            format!("0 sha256 {d} hex:aabb 1 4096 4096 0 0d318174-56b0-4d6e-a324-ac1e7e7d235d"),
        ),
    ] {
        let r = root(&format!("{options} --salt aabb"));
        t.steps(
            &format!("without a superblock {without}"),
            "true",
            &format!(
                "init {h}\nverity_without_header {without}\ninfo\nactivate_key v hex:{r} 1\n{STATE}\ndeactivate v 0"
            ),
        );
    }
    // As systemd opens images: only the type, and the device for the data after that
    let r = root("--salt aabb");
    for (what, steps) in [
        (
            "loaded by its type",
            format!(
                "init {h}\nload VERITY\ninfo\nset_data {d}\ninfo\nactivate_key v hex:{r} 1\n{STATE}\ninit_by_name v\ninfo\nhas_signature\nkey -1 -\ndeactivate v 8"
            ),
        ),
        (
            "loaded by its type, both devices",
            format!(
                "init_data {h} {d}\nload VERITY\ninfo\nactivate_key v hex:{r} 1\ndeactivate v 0"
            ),
        ),
        (
            "loaded by its type, without the data",
            format!("init {h}\nload VERITY\nactivate_key v hex:{r} 1\ndeactivate v 0"),
        ),
        (
            "loaded, but it is something else",
            format!("init {d}\nload VERITY\ninfo\nload INTEGRITY\nload TCRYPT\nload BITLK\ninfo"),
        ),
        (
            "loaded as something else",
            format!("init {h}\nload INTEGRITY\nload TCRYPT\nload BITLK\ninfo\nload VERITY\ninfo"),
        ),
    ] {
        t.steps(what, "true", &steps);
    }
    // In the namespace of a service the devices below can be missing.
    t.steps(
        "active, but its devices have no node",
        "true",
        &format!(
            "init {h}\nload VERITY\nset_data {d}\nactivate_key v hex:{r} 1\nsh cp -a {d} data-node; cp -a {h} hash-node; rm {d} {h}\ninit_by_name v\ninfo\n\
             has_signature\nkey -1 -\nactive v\ndeactivate_by_name v 0\nactive v\nsh mv data-node {d}; mv hash-node {h}"
        ),
    );
    // What goes wrong
    let r = root("--salt aabb");
    let wrong = r.replace(['a', '1'], "b");
    let open = |more: &str| {
        format!("init_data {h} {d}\nload_verity 0 - 0 0\n{more}\nsh dmsetup ls\ndeactivate v 0")
    };
    for (what, steps) in [
        ("wrong hash", open(&format!("activate_key v hex:{wrong} 1\n{STATE}"))),
        ("short hash", open("activate_key v hex:0011 1")),
        ("no name", open(&format!("activate_key - hex:{r} 1"))),
        ("no hash", open("activate_key v - 1")),
        ("twice", open(&format!("activate_key v hex:{r} 1\nactivate_key v hex:{r} 1"))),
        ("data in use", open(&format!("activate_key v hex:{r} 1\nactivate_key w hex:{r} 1\ndeactivate w 0"))),
        ("long name", open(&format!("activate_key {0} hex:{r} 1\nsh dmsetup info -c -o uuid --noheadings\ndeactivate {0} 0", "n".repeat(100)))),
        ("too long name", open(&format!("activate_key {} hex:{r} 1", "n".repeat(130)))),
        ("bad name", open(&format!("activate_key a/b hex:{r} 1"))),
        ("signature", open(&format!("activate_signed v hex:{r} nosignature 1\nhas_signature"))),
        ("no data", format!("init {h}\nload_verity 0 - 0 0\nactivate_key v hex:{r} 1\ndeactivate v 0")),
        ("small data", format!("init_data {h} {small}\nload_verity 0 - 0 0\nactivate_key v hex:{r} 1\ndeactivate v 0")),
        ("no superblock", format!("init {d}\nload_verity 0 - 0 0\ninfo\nkey -1 -\nactivate_key v hex:{r} 1")),
        ("odd offset", format!("init {h}\nload_verity 100 - 0 0")),
        ("offset behind the end", format!("init {h}\nload_verity 1048576 - 0 0")),
        ("no such device", "init /dev/nosuch\ninit /dev\ninit /dev/null\ninit_data /dev/nosuch /dev/null\ninit_by_name nosuch".to_owned()),
        ("no such data", format!("init_data {h} /dev/nosuch\ninit {h}\nset_data /dev/nosuch\nset_data /dev/null")),
        ("not loaded", format!("init {h}\ninfo\nhas_signature\nkey -1 -\nactivate_key v hex:{r} 1\nactivate_signed v hex:{r} x 1")),
        ("not active", format!("init {h}\ndeactivate v 0\ndeactivate v 1\ndeactivate v 2\ndeactivate_by_name v 0\nactive v\nactive a/b")),
    ] {
        t.steps(what, "true", &steps);
    }
    // Something else has it open.
    for flags in [0, 1, 2] {
        t.steps(
            &format!("deactivated while in use, flags {flags}"),
            "true",
            &format!(
                "init_data {h} {d}\nload_verity 0 - 0 0\nactivate_key v hex:{r} 1\nsh (sleep 8 </dev/mapper/v >/dev/null 2>&1 &) ; sleep 0.5\n\
                 deactivate v {flags}\nsh dmsetup info -c --noheadings -o name,open; dmsetup table\nsh sleep 9; dmsetup ls\ndeactivate v 0"
            ),
        );
    }
    // Damaged data
    sh(&format!(
        "cp data keep; printf x | dd of={d} bs=1 seek=1000000 conv=notrunc 2>/dev/null; sync"
    ));
    t.steps("damaged data", "true", &open(&format!("activate_key v hex:{r} 1\nsh dmsetup status v; cat /dev/mapper/v | wc -c; dmsetup status v")));
    sh(&format!(
        "dd if=keep of={d} bs=1M conv=notrunc 2>/dev/null; sync"
    ));

    // Made by each, opened by each
    for (blocks, salt) in [
        ("4096 4096", "hex:0011"),
        ("4096 4096", "-"),
        ("512 4096", "hex:00"),
        ("4096 512", "hex:ff"),
        ("4096 1000", "-"),
        ("1048576 4096", "-"),
    ] {
        t.steps(
            &format!("hashes for blocks of {blocks}, salt {salt}"),
            &format!("dd if=/dev/zero of={h} bs=1M count=1 2>/dev/null; sync"),
            &format!(
                "init {h}\nformat_verity {UUID} {d} {blocks} {salt}\ninfo\nkey -1 -\nsh sha256sum < {h}\ndrop"
            ),
        );
    }
    t.steps(
        "hashes that do not fit",
        "truncate -s 8192 tiny",
        &format!("init tiny\nformat_verity {UUID} {d} 512 512 -\nsh stat -c %s tiny\ninit {d}\nformat_verity {UUID} {d} 4096 4096 -\ninit {h}\nformat_verity nouuid {d} 4096 4096 -"),
    );
    t.finish("verity");
}

#[test]
#[ignore = "wants root in a virtual machine"]
fn integrity() {
    need_vm();
    directory();
    let mut t = Tally::default();
    sh("truncate -s 16M disk; head -c 32 /dev/zero | tr '\\0' k > key");
    let l = loops(&["disk"]);
    let d = l[0].as_str();
    let flags: [u32; 7] = [
        0,
        1,
        1 << 3,
        1 << 12,
        1 << 12 | 1 << 20,
        1 << 4,
        1 << 3 | 1 << 12,
    ];
    for (options, algorithm, key) in [
        ("--integrity crc32c", "crc32c", "-"),
        ("--integrity crc32", "crc32", "-"),
        ("--integrity xxhash64", "xxhash64", "-"),
        ("--integrity sha1", "sha1", "-"),
        ("--integrity sha256 --sector-size 4096", "sha256", "-"),
        (
            "--integrity hmac-sha256 --integrity-key-file key --integrity-key-size 32",
            "hmac(sha256)",
            "@key",
        ),
    ] {
        sh(&format!("integritysetup -q format {options} {d}"));
        for flags in flags {
            for (watermark, time) in [(0, 0), (30, 500)] {
                t.steps(
                    &format!("{algorithm}, flags {flags:#x}, {watermark} {time}"),
                    "true",
                    &format!(
                        "init {d}\nload_integrity {watermark} {time} {algorithm}\ninfo\nactivate_key v {key} {flags}\n{STATE}\ndrop\n\
                         init_by_name v\ninfo\ndeactivate v 0"
                    ),
                );
            }
        }
        // Written by one, read by the other
        for (a, b) in [(SIDES[0], SIDES[1]), (SIDES[1], SIDES[0])] {
            let with = |command: &str| {
                format!(
                    "init {d}\nload_integrity 0 0 {algorithm}\nactivate_key v {key} 0\nsh {command}\ndeactivate v 0"
                )
            };
            run(
                a,
                &with(
                    "head -c 1M /dev/urandom | tee random | dd of=/dev/mapper/v bs=64k iflag=fullblock 2>/dev/null; sync",
                ),
            );
            let read = run(
                b,
                &with("head -c 1M /dev/mapper/v | cmp - random && echo the same"),
            );
            assert!(read.contains("\nthe same"), "{read}");
        }
    }
    // Once a volume was opened like this, what is discarded has tags, too.
    let hmac = "--integrity hmac-sha256 --integrity-key-file key --integrity-key-size 32";
    let keyed = format!("integritysetup open {hmac} --allow-discards-keyed {d} v");
    sh(&format!(
        "integritysetup -q format {hmac} {d}; {keyed}; integritysetup close v"
    ));
    for flags in [0, 1 << 3] {
        t.steps(
            &format!("discards with tags, flags {flags:#x}"),
            "true",
            &format!(
                "init {d}\nsh head -c 28 {d} | tail -c 4 | od -An -tx1\nload_integrity 0 0 hmac(sha256)\nactivate_key v @key {flags}\n{STATE}\ndrop\n\
                 init_by_name v\ninfo\ndeactivate v 0"
            ),
        );
    }
    t.steps(
        "active, and discards with tags",
        "true",
        &format!("sh {keyed}\ninit_by_name v\ninfo\nactive v\ndeactivate v 0"),
    );
    sh(&format!("integritysetup -q format --integrity crc32c {d}"));
    let open = |algorithm: &str, more: &str| {
        format!(
            "init {d}\nload_integrity 0 0 {algorithm}\n{more}\nsh dmsetup table\ndeactivate v 0"
        )
    };
    for (what, steps) in [
        ("another algorithm", open("sha256", "activate_key v - 0")),
        ("no such algorithm", open("foo", "activate_key v - 0")),
        ("a key for none", open("crc32c", "activate_key v 0123 0")),
        ("no key", open("hmac(sha256)", "activate_key v - 0")),
        ("no name", open("crc32c", "activate_key - - 0")),
        (
            "twice",
            open(
                "crc32c",
                "activate_key v - 0\nactivate_key v - 0\nactivate_key w - 0\nkey -1 -",
            ),
        ),
    ] {
        t.steps(what, "true", &steps);
    }
    sh(&format!(
        "dd if=/dev/zero of={d} bs=4096 count=1 2>/dev/null; sync"
    ));
    t.steps(
        "no superblock",
        "true",
        &open("crc32c", "activate_key v - 0"),
    );
    // Superblocks with one byte changed: both refuse the same ones, and the kernel is the judge of the others.
    sh(&format!(
        "integritysetup -q format --integrity crc32c {d}; head -c 4096 {d} > good"
    ));
    for (at, values) in [
        (0, [0, 73]),
        (8, [0, 8]),
        (10, [0, 255]),
        (12, [0, 255]),
        (17, [1, 0]),
        (24, [2, 255]),
        (28, [3, 23]),
        (28, [22, 255]),
    ] {
        for v in values {
            t.steps(
                &format!("byte {at} is {v}"),
                &format!("dd if=good of={d} conv=notrunc 2>/dev/null; printf '\\{v:o}' | dd of={d} bs=1 seek={at} conv=notrunc 2>/dev/null; sync"),
                &open("crc32c", &format!("activate_key v - 0\n{STATE}")),
            );
        }
    }
    t.steps(
        "active, but its device has no node",
        "true",
        &format!(
            "init {d}\nload_integrity 0 0 crc32c\nactivate_key v - 0\nsh cp -a {d} node; rm {d}\ninit_by_name v\ninfo\nactive v\n\
             deactivate_by_name v 0\nactive v\nsh mv node {d}"
        ),
    );
    // The tags on another device than the data
    sh("truncate -s 24M data; truncate -s 4M tags");
    let l = loops(&["tags", "data"]);
    for (options, algorithm, key) in [
        ("--integrity crc32c", "crc32c", "-"),
        (
            "--integrity hmac-sha256 --integrity-key-file key --integrity-key-size 32 --sector-size 4096",
            "hmac(sha256)",
            "@key",
        ),
    ] {
        for (m, d) in [(l[0].as_str(), l[1].as_str()), ("tags", "data")] {
            sh(&format!(
                "integritysetup -q format {options} --data-device {d} {m}"
            ));
            for flags in [0, 1, 1 << 12, 1 << 3 | 1 << 4] {
                t.steps(
                    &format!("{algorithm} for {d} on {m}, flags {flags:#x}"),
                    "true",
                    &format!(
                        "init {m}\nload_integrity 0 0 {algorithm}\nset_data {d}\ninfo\nactivate_key v {key} {flags}\n{STATE}\n\
                         drop\ninit_by_name v\ninfo\ndeactivate v 0"
                    ),
                );
            }
        }
    }
    let (m, d) = (&l[0], &l[1]);
    for (what, steps) in [
        (
            "no such device for the data",
            format!("init {m}\nload_integrity 0 0 crc32c\nset_data nosuch\ninfo"),
        ),
        (
            "the wrong way round",
            format!("init {d}\nload_integrity 0 0 crc32c\nset_data {m}\nactivate_key v @key 0"),
        ),
        (
            "the device for the data in use",
            format!(
                "init {m}\nload_integrity 0 0 hmac(sha256)\nset_data {d}\nsh mkfs.ext4 -qF {d} >/dev/null; mount --mkdir {d} mounted\nactivate_key v @key 0\nsh umount mounted"
            ),
        ),
    ] {
        t.steps(what, "true", &steps);
    }
    t.finish("integrity");
}

/// Part of images.conf in cryptsetup's `bitlk-images.tar.xz`: what an image is called, and what it says about it
fn bitlk_images(dir: &str) -> Vec<(String, std::collections::HashMap<String, String>)> {
    let mut images: Vec<(String, std::collections::HashMap<String, String>)> = Vec::new();
    for line in std::fs::read_to_string(format!("{dir}/images.conf"))
        .unwrap()
        .lines()
    {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            images.push((name.to_owned(), std::collections::HashMap::new()));
        } else if let (Some((_, image)), Some((name, value))) =
            (images.last_mut(), line.split_once('='))
            && !value.is_empty()
        {
            image.insert(name.to_owned(), value.to_owned());
        }
    }
    images
}

/// Every image with every key that there is for it, and what does not fit.
#[test]
#[ignore = "wants root in a virtual machine, and cryptsetup's images in $CRYPTSETUP_IMAGES"]
fn bitlk() {
    need_vm();
    let dir = images("bitlk-images");
    directory();
    let mut t = Tally::default();
    let mut right = 0;
    for (name, image) in bitlk_images(&dir) {
        let get = |k: &str| image.get(k).map_or("-", String::as_str);
        let mut keys = vec![
            ("passphrase", get("PW").to_owned()),
            ("recovery", get("RP").to_owned()),
        ];
        keys.push(("second recovery", get("RP2").to_owned()));
        for guid in [get("SK_VMK_GUID").to_uppercase()] {
            keys.push((
                "startup key",
                if guid == "-" {
                    guid
                } else {
                    format!("@{dir}/{guid}.BEK")
                },
            ));
        }
        keys.retain(|k| k.1 != "-");
        keys.extend([
            ("nothing", "-".to_owned()),
            ("a wrong passphrase", "wrong".to_owned()),
            (
                "a wrong recovery key",
                "042647-302313-590458-071500-554323-116567-412181-516978".to_owned(),
            ),
            (
                "another startup key",
                format!("@{dir}/4381F759-C4F8-4DE0-BB61-FC33A831BDA5.BEK"),
            ),
        ]);
        for (what, key) in keys {
            let steps = format!(
                "init {dir}/{name}.img\nload BITLK\ninfo\nkey -1 {key}\nactivate_pass v -1 {key} 1\n{STATE}\ndeactivate v 0\nactive v"
            );
            if !is_wanted(&name) {
                continue;
            }
            // For libcryptsetup it is the last way to open the volume that decides about the error, and with a key that is not the right one it is
            // EINVAL or EPERM. Ours is EPERM, so that somebody is asked again.
            let [library, ours] = SIDES.map(|side| run(side, &steps));
            let library = library.replace("\nEINVAL\n", "\nEPERM\n");
            t.compare(
                &format!("{name}, {what}"),
                &library,
                &ours.replace("\nEINVAL\n", "\nEPERM\n"),
            );
            let out = ours;
            if let Some(sum) = image.get("SHA256SUM")
                && out.contains(sum.as_str())
            {
                right += 1;
            }
        }
    }
    println!("{right} times the volume had the content that images.conf says");

    // Options, and what an active volume says about itself
    let good = format!("{dir}/bitlk-aes-xts-128.img");
    let steps = |s: &str| format!("init test\nload BITLK\n{s}\ndeactivate_by_name v 0");
    let prepare = format!("cp --sparse=always {good} test; chmod u+w test");
    for (what, s) in [
        (
            "for writing",
            "activate_pass v -1 anaconda 0\nsh echo x | dd of=/dev/mapper/v bs=1 seek=50000000 conv=fsync 2>/dev/null\n",
        ),
        (
            "private, with discards",
            "activate_pass v -1 anaconda 0x18\n",
        ),
        (
            "with other flags",
            "activate_pass v -1 anaconda 0x3000040\n",
        ),
        (
            "a slot",
            "activate_pass v 0 anaconda 0\nactivate_pass v 1 anaconda 0\n",
        ),
        (
            "the key",
            "key -1 anaconda\nactivate_key v hex:00 0\nactivate_key v - 0\nactivate_key - hex:00 0\n\
             activate_key - hex:cc493ad40376cf719d3725073d5c1a6ca5759fc4ad179c95572f16c01a260d66 0\n\
             activate_key v hex:cc493ad40376cf719d3725073d5c1a6ca5759fc4ad179c95572f16c01a260d66 0\n",
        ),
        (
            "an old name",
            "sh dmsetup create v --table '0 8 zero'\nactivate_pass v -1 anaconda 0\nsh dmsetup remove v\n",
        ),
        (
            "by its name",
            "activate_pass v -1 anaconda 0\ninit_by_name v\ninfo\nactive v\nkey -1 anaconda\nresize v 0\n",
        ),
        (
            "nothing below",
            "sh losetup -D\nset_data nosuch\nset_data test\ninfo\n",
        ),
    ] {
        t.steps(what, &prepare, &steps(&format!("{s}{STATE}")));
    }

    // Loading something else
    for (what, damage) in [
        ("nothing", "truncate -s 0 test; truncate -s 1M test"),
        ("empty", "truncate -s 0 test"),
        ("cut off", "truncate -s 40M test"),
        (
            "no boot sector",
            "dd if=/dev/zero of=test bs=512 count=1 conv=notrunc 2>/dev/null",
        ),
        (
            "version 1",
            "printf '\\353\\122\\220' | dd of=test bs=1 conv=notrunc 2>/dev/null",
        ),
        (
            "another boot code",
            "printf x | dd of=test bs=1 conv=notrunc 2>/dev/null",
        ),
        (
            "sectors of 1024",
            "printf '\\000\\004' | dd of=test bs=1 seek=11 conv=notrunc 2>/dev/null",
        ),
        (
            "sectors of 0",
            "printf '\\000\\000' | dd of=test bs=1 seek=11 conv=notrunc 2>/dev/null",
        ),
        (
            "another type",
            "printf x | dd of=test bs=1 seek=160 conv=notrunc 2>/dev/null",
        ),
    ] {
        t.steps(
            what,
            &format!("{prepare}; {damage}"),
            &steps("info\nactivate_pass v -1 anaconda 1"),
        );
    }
    t.finish("bitlk");
}

/// Bytes of the metadata that are changed in all three copies, with a checksum that is right.
#[test]
#[ignore = "wants root in a virtual machine, and cryptsetup's images in $CRYPTSETUP_IMAGES"]
fn bitlk_damaged() {
    use std::os::unix::fs::FileExt;
    need_vm();
    directory();
    let mut t = Tally::default();
    let (mut opened, mut refused) = (0, 0);
    // The protection of the first is suspended, so that all goes quickly.
    let good = images("bitlk-images/bitlk-aes-xts-128-clearkey-only.img");
    sh(&format!("cp --sparse=always {good} good; chmod u+w good"));
    let file = std::fs::File::open("good").unwrap();
    let mut boot = [0; 512];
    file.read_exact_at(&mut boot, 0).unwrap();
    let copies: Vec<u64> = (0..3)
        .map(|i| u64::from_le_bytes(boot[176 + 8 * i..][..8].try_into().unwrap()))
        .collect();
    let mut head = [0; 16];
    file.read_exact_at(&mut head, copies[0]).unwrap();
    let size = usize::from(u16::from_le_bytes([head[8], head[9]])) * 16;
    let crc32 = |data: &[u8]| {
        !data.iter().fold(!0u32, |mut c, b| {
            c ^= u32::from(*b);
            (0..8).fold(c, |c, _| c >> 1 ^ 0xEDB8_8320 & (c & 1).wrapping_neg())
        })
    };
    let used = 64 + {
        let mut b = [0; 4];
        file.read_exact_at(&mut b, copies[0] + 64).unwrap();
        u32::from_le_bytes(b) as usize
    };
    // All of the headers, and some of the rest
    let places = (0..used).filter(|i| *i < 180 || i % 7 == 0);
    for at in places {
        let mut metadata = vec![0; size];
        file.read_exact_at(&mut metadata, copies[0]).unwrap();
        let value = [0, 1, 0xff, metadata[at] ^ 0x10][at % 4];
        if value == metadata[at] {
            continue;
        }
        metadata[at] = value;
        sh("cp --sparse=always good forged");
        let forged = std::fs::OpenOptions::new()
            .write(true)
            .open("forged")
            .unwrap();
        for c in &copies {
            forged.write_all_at(&metadata, *c).unwrap();
            forged
                .write_all_at(&crc32(&metadata).to_le_bytes(), c + size as u64 + 4)
                .unwrap();
        }
        let out = SIDES.map(|side| {
            let out = run(side, "init forged\nload BITLK\ninfo\nkey -1 -\nactivate_pass v -1 - 1\nsh dmsetup table v 2>/dev/null; dmsetup remove v 2>/dev/null");
            let lines = out.lines().filter(|l| !l.starts_with("message"));
            lines.map(|l| if l.starts_with('E') { "fails" } else { l }).collect::<Vec<_>>().join("\n")
        });
        let ours_opens = out[1].contains(" crypt ");
        opened += usize::from(ours_opens);
        // A size that is not true is refused by us at once, and by C later on.
        if out[0] != out[1] && !ours_opens && !out[0].contains(" crypt ") {
            refused += 1;
            println!(
                "{}",
                out[1]
                    .lines()
                    .zip(out[0].lines())
                    .find(|(a, b)| a != b)
                    .map_or(String::new(), |(a, b)| format!("byte {at}: C {b}, R {a}"))
            );
            continue;
        }
        t.compare(&format!("byte {at} is {value:#x}"), &out[0], &out[1]);
    }
    println!("{opened} are opened by us, {refused} by neither side, but refused at another step");
    t.finish("bitlk_damaged");
}

/// A VeraCrypt volume of 1 MiB with AES. Key files and passphrase are put together here once more, so that it is not the crate that says what is right.
fn new_veracrypt(file: &str, passphrase: &[u8], keyfiles: &[Vec<u8>]) {
    use sd_crypt::cipher::{Direction, KernelCipher};
    let crc32 = |data: &[u8]| {
        !data.iter().fold(!0u32, |mut c, b| {
            c ^= u32::from(*b);
            (0..8).fold(c, |c, _| c >> 1 ^ 0xEDB8_8320 & (c & 1).wrapping_neg())
        })
    };
    let mut pool = vec![0u8; if passphrase.len() > 64 { 128 } else { 64 }];
    for file in keyfiles {
        let states = (1..=file.len()).flat_map(|n| (!crc32(&file[..n])).to_be_bytes());
        for (i, b) in states.enumerate() {
            let at = i % pool.len();
            pool[at] = pool[at].wrapping_add(b);
        }
    }
    for (b, p) in pool.iter_mut().zip(passphrase) {
        *b = b.wrapping_add(*p);
    }
    let password = if keyfiles.is_empty() {
        passphrase
    } else {
        &pool
    };

    let mut plain = [0u8; 448];
    plain[..4].copy_from_slice(b"VERA");
    plain[4..6].copy_from_slice(&5u16.to_be_bytes());
    plain[36..44].copy_from_slice(&(1u64 << 19).to_be_bytes());
    plain[44..52].copy_from_slice(&131_072u64.to_be_bytes());
    plain[64..68].copy_from_slice(&512u32.to_be_bytes());
    for (i, b) in plain[192..].iter_mut().enumerate() {
        *b = i as u8;
    }
    let sum = crc32(&plain[192..]).to_be_bytes();
    plain[8..12].copy_from_slice(&sum);
    let sum = crc32(&plain[..188]).to_be_bytes();
    plain[188..192].copy_from_slice(&sum);
    let mut volume = vec![9u8; 1 << 20];
    let key = sd_crypt::hash::Hash::Sha512
        .pbkdf2(password, &volume[..64], 500_000, 64)
        .unwrap();
    let cipher = KernelCipher::new("xts(aes)", &key).unwrap();
    cipher
        .crypt(Direction::Encrypt, &[0; 16], &plain, &mut volume[64..512])
        .unwrap();
    std::fs::write(file, volume).unwrap();
}

/// All of cryptsetup's images, each as what its name says that it is. Nobody has told us the passphrase of those with `pw72`.
#[test]
#[ignore = "wants root in a virtual machine, and cryptsetup's images in $CRYPTSETUP_IMAGES"]
fn tcrypt() {
    need_vm();
    const LEGACY: u32 = 1;
    const HIDDEN: u32 = 2;
    const SYSTEM: u32 = 8;
    const VERA: u32 = 16;
    let dir = images("tcrypt-images");
    directory();
    let mut t = Tally::default();
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.contains('_'))
        .collect();
    names.sort();
    let state = "sh udevadm settle; for i in v v_1 v_2; do dmsetup table --showkeys $i; dmsetup info -c --noheadings -o uuid,readonly,open $i; done 2>&1; \
                 sha256sum </dev/mapper/v; udevadm info -q property /dev/mapper/v | grep -E '^DM_'";
    let (passphrase, other) = ("a".repeat(12), "b".repeat(12));
    let opens = |out: &str| out.contains(" crypt ");
    let (mut opened, mut only_ours) = (0, 0);
    for name in &names {
        let is = |s: &str| name.contains(s);
        if is("pw72") || !is_wanted(name) {
            continue;
        }
        let mut flags = LEGACY;
        if is("vc") {
            flags |= VERA;
        }
        if is("sys_") {
            flags |= SYSTEM;
        }
        let pim = if is("vcpim") { 1234 } else { 0 };
        let one = format!("{dir}/keyfile1");
        let both = format!("{one},{dir}/keyfile2");
        // With a key file missing everything is tried in vain, which takes a minute.
        let files = match name {
            n if n.starts_with("tck") || n == "vck_1-sha512-xts-aes" => vec![one, both],
            _ if is("ck_") => vec![both],
            _ => vec!["-".to_owned()],
        };
        let passphrases = if is("nopw") {
            vec!["-"]
        } else {
            vec![&passphrase[..]]
        };
        let mut cases = Vec::new();
        for f in &files {
            for p in &passphrases {
                cases.push((format!("{p} {f} {flags} {pim}"), flags));
            }
        }
        if is("hidden") {
            cases.push((
                format!("{other} - {} {pim}", flags | HIDDEN),
                flags | HIDDEN,
            ));
        }
        for (params, flags) in cases {
            let steps = format!(
                "init {dir}/{name}\nload_tcrypt {params}\ninfo\nkey -1 -\nactivate_key - - 0\nactivate_key v - 1\n{state}\ninit_by_name v\ninfo\nkey -1 -\n\
                 deactivate v 0\nactive v\nactive v_1\nactive v_2"
            );
            // The library's crypto backend does not have every hash, and says so.
            let has = |l: &&str| !l.ends_with("not available, skipping.");
            let [library, out] = SIDES.map(|side| run(side, &steps));
            if library.lines().any(|l| !has(&l)) && !opens(&library) && opens(&out) {
                println!("only we have the hash for {name}");
                only_ours += 1;
                continue;
            }
            let library = library.lines().filter(has).collect::<Vec<_>>().join("\n");
            t.compare(
                &format!("{name}, flags {flags}, {params}"),
                &library,
                out.trim_end(),
            );
            opened += usize::from(opens(&out));
        }
    }
    println!(
        "{opened} of {} are opened by both, {only_ours} more only by us",
        t.count()
    );

    // Passphrases that are longer than what TrueCrypt takes, and key files that go around the pool more than once
    let keyfiles = [
        vec![0x5a; 10],
        (0..=255).cycle().take(3000).collect::<Vec<u8>>(),
    ];
    for (i, k) in keyfiles.iter().enumerate() {
        std::fs::write(format!("key{i}"), k).unwrap();
    }
    for size in [0usize, 1, 63, 64, 65, 72, 127, 128] {
        for n in 0..3 {
            let p: String = ('a'..='z').cycle().take(size).collect();
            let what = format!("{size} characters and {n} key files");
            if !is_wanted(&what) {
                continue;
            }
            new_veracrypt("test", p.as_bytes(), &keyfiles[..n]);
            let k = ["-", "key0", "key0,key1"][n];
            let p = if size == 0 { "-" } else { &p[..] };
            let out = t.steps(&what, "true", &format!(
                "init test\nload_tcrypt {p} {k} 16 0\ninfo\nkey -1 -\nactivate_key v - 0\n{state}\ndeactivate v 0"
            ));
            // With nothing at all C gives up before it tries.
            assert!(opens(&out) || size == 0 && n == 0, "{size} {n} {out}");
        }
    }

    // Only one that is quickly opened, with parameters that do not fit
    let good = format!("{dir}/tc_5-sha512-xts-serpent-twofish-aes");
    let p = &passphrase[..];
    let prepare = format!("cp {good} test; chmod u+w test");
    for (what, steps) in [
        (
            "a wrong passphrase",
            "load_tcrypt wrong - 1 0\ninfo\nactivate_key v - 0".to_owned(),
        ),
        ("no passphrase", "load_tcrypt - - 1 0\ninfo".to_owned()),
        (
            "one that is too long",
            format!("load_tcrypt {} - 1 0", "a".repeat(65)),
        ),
        (
            "too long for VeraCrypt",
            format!("load_tcrypt {} - 17 1", "a".repeat(129)),
        ),
        ("no key file", format!("load_tcrypt {p} nosuch 1 0")),
        (
            "without the modes of old volumes",
            format!("load_tcrypt {p} - 0 0\ninfo"),
        ),
        (
            "hidden, but it is not",
            format!("load_tcrypt {p} - 3 0\ninfo"),
        ),
        (
            "a system, but it is not",
            format!("load_tcrypt {p} - 9 0\ninfo"),
        ),
        (
            "a name that is in use",
            format!(
                "load_tcrypt {p} - 1 0\nsh dmsetup create v --table '0 8 zero'\nactivate_key v - 0\ndeactivate v 0\nsh dmsetup remove v 2>/dev/null; true"
            ),
        ),
        (
            "a name below that is in use",
            format!(
                "load_tcrypt {p} - 1 0\nsh dmsetup create v_1 --table '0 8 zero'\nactivate_key v - 0\ndeactivate v 0\nsh dmsetup remove v_1; dmsetup remove v_2 2>/dev/null; true"
            ),
        ),
        (
            "a name of a type",
            "load BITLK\nload_tcrypt - - 0 0\nset_data test".to_owned(),
        ),
        (
            "for writing",
            format!(
                "load_tcrypt {p} - 1 0\nactivate_key v - 0\nsh echo x | dd of=/dev/mapper/v bs=1 seek=5000 conv=fsync 2>/dev/null; sha256sum < test\ndeactivate_by_name v 0"
            ),
        ),
        (
            "with discards, private",
            format!(
                "load_tcrypt {p} - 1 0\nactivate_key v - 0x18\n{state}\ndeactivate_by_name v 0"
            ),
        ),
        (
            "in use",
            format!(
                "load_tcrypt {p} - 1 0\nactivate_key v - 0\nsh sleep 3 </dev/mapper/v >/dev/null & sleep .3\ndeactivate_by_name v 0\nsh sleep 3; true\ndeactivate_by_name v 0\nactive v_2"
            ),
        ),
        (
            "cut off",
            format!("sh truncate -s 100000 test\nload_tcrypt {p} - 1 0\nactivate_key v - 0"),
        ),
        (
            "resized",
            format!(
                "load_tcrypt {p} - 1 0\nactivate_key v - 0\nresize v 100\nresize v 0\nsh dmsetup table v; dmsetup table v_1\ndeactivate_by_name v 0"
            ),
        ),
    ] {
        t.steps(what, &prepare, &format!("init test\n{steps}"));
    }
    t.steps(
        "active, but its device has no node",
        &format!("{prepare}; [ -e tc ] || losetup --show -f test > tc"),
        &format!(
            "sh ln -sf $(cat tc) link\ninit link\nload_tcrypt {p} - 1 0\nactivate_key v - 0\nsh cp -a $(cat tc) node; rm $(cat tc)\ninit_by_name v\ninfo\n\
             deactivate_by_name v 0\nactive v\nactive v_1\nsh mv node $(cat tc)"
        ),
    );
    // libcryptsetup leaves what it has set up so far.
    let steps = format!(
        "init {good}\nload_tcrypt {p} - 1 0\nsh dmsetup create v_1 --table '0 8 zero'\nactivate_key v - 1\nsh dmsetup ls; dmsetup remove v_1"
    );
    let out = run(Side::Crate, &steps);
    assert!(out.contains("v_1") && !out.contains("v_2\t"), "{out}");
    t.finish("tcrypt");
}
