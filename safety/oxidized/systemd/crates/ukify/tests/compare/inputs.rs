//! The files that images are made of.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sd_compress::{Compression, Compressor};

use crate::harness::{Random, find_program};

const STUBS: &str = "/usr/lib/systemd/boot/efi";

pub struct Inputs {
    pub dir: PathBuf,
    pub linux_stub: PathBuf,
    pub addon_stub: PathBuf,
    pub kernels: Vec<PathBuf>,
    pub initrds: Vec<PathBuf>,
    pub texts: Vec<PathBuf>,
    pub blobs: Vec<PathBuf>,
    pub splashes: Vec<PathBuf>,
    pub hwids: Vec<PathBuf>,
    pub firmware: Vec<PathBuf>,
    pub profiles: Vec<PathBuf>,
    pub images: Vec<PathBuf>,
    pub key: PathBuf,
    pub public_key: PathBuf,
    pub certificate: PathBuf,
    pub nss: Option<PathBuf>,
}

fn write(dir: &Path, name: &str, data: impl AsRef<[u8]>) -> PathBuf {
    let path = dir.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, data).unwrap();
    path
}

fn compress(type_: Compression, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut compressor = Compressor::new(type_).unwrap();
    compressor.write(data, &mut out).unwrap();
    compressor.finish(&mut out).unwrap();
    out
}

/// With a compressed payload like the kernel has it on AArch64
fn zboot(kind: &str, payload: &[u8]) -> Vec<u8> {
    let mut image = b"MZ\0\0zimg".to_vec();
    image.extend(64u32.to_le_bytes());
    image.extend((payload.len() as u32).to_le_bytes());
    image.resize(24, 0);
    image.extend(kind.as_bytes());
    image.resize(64, 0);
    image.extend(payload);
    image.extend([1, 2, 3, 4]);
    image
}

fn x86(version: &str) -> Vec<u8> {
    let mut image = vec![0; 0x200];
    image.extend(b"\xeb\x6aHdrS");
    image.resize(0x20e, 0);
    image.extend(0x100u16.to_le_bytes());
    image.resize(0x300, 0);
    image.extend(version.as_bytes());
    image.push(0);
    image.resize(0x1000, 7);
    image
}

/// With a header of `size` bytes, and behind the first 40 of them the masks
fn bitmap(
    size: u32,
    width: i32,
    height: i32,
    depth: u16,
    compression: u32,
    masks: &[u32],
) -> Vec<u8> {
    let mut data = b"BM".to_vec();
    data.extend([0; 12]);
    data.extend(size.to_le_bytes());
    if size == 12 {
        data.extend((width as u16).to_le_bytes());
        data.extend((height as u16).to_le_bytes());
    } else {
        data.extend(width.to_le_bytes());
        data.extend(height.to_le_bytes());
    }
    data.extend(1u16.to_le_bytes());
    data.extend(depth.to_le_bytes());
    data.extend(compression.to_le_bytes());
    data.resize(54, 0);
    for mask in masks {
        data.extend(mask.to_le_bytes());
    }
    data.resize(data.len().max(14 + size as usize), 0);
    data.extend([0x55; 4096]);
    data
}

fn splashes(dir: &Path, random: &mut Random) -> Vec<PathBuf> {
    let mut all = vec![
        write(dir, "splash-24", bitmap(40, 10, 20, 24, 0, &[])),
        write(
            dir,
            "splash-32",
            bitmap(40, 640, -480, 32, 3, &[0xff_0000, 0xff00, 0xff]),
        ),
        write(dir, "splash-8", bitmap(12, 1, 1, 8, 0, &[])),
        write(dir, "splash-text", "GIF89a"),
        write(dir, "splash-cut", &bitmap(40, 1, 1, 8, 0, &[])[..40]),
        write(dir, "splash-huge", bitmap(40, 20000, 20000, 8, 0, &[])),
        write(dir, "splash-flat", bitmap(40, 20, 0, 8, 0, &[])),
    ];
    for i in 0..60 {
        let size = *random.pick(&[12, 16, 40, 52, 56, 64, 108, 124]);
        let depth = *random.pick(&[1, 2, 4, 8, 15, 16, 24, 32, 32]);
        let compression = *random.pick(&[0, 1, 2, 3, 3, 3, 3, 4, 6]);
        let mask = [0, 0xff, 0xff00, 0xff_0000, 0xff00_0000];
        let masks = match random.below(6) {
            0 => [0xff_0000, 0xff00, 0xff, *random.pick(&mask)],
            1 => [0xff00_0000, 0xff_0000, 0xff00, *random.pick(&mask)],
            2 => [0xff, 0xff00, 0xff_0000, *random.pick(&mask)],
            3 => [0xf800, 0x7e0, 0x1f, *random.pick(&mask)],
            4 => [0x7c00, 0x3e0, 0x1f, *random.pick(&mask)],
            _ => [0; 4].map(|_| *random.pick(&mask)),
        };
        let data = bitmap(size, 7, 9, depth, compression, &masks);
        all.push(write(dir, &format!("splash-{i}"), data));
    }
    all
}

/// With a table of signatures that has one, which nobody looks into.
fn signed(stub: &[u8]) -> Vec<u8> {
    let mut data = stub.to_vec();
    data.resize(data.len().next_multiple_of(8), 0);
    let optional = u32::from_le_bytes(data[60..64].try_into().unwrap()) as usize + 24;
    let table = [data.len() as u32, 16].map(u32::to_le_bytes).concat();
    data[optional + 112 + 4 * 8..][..8].copy_from_slice(&table);
    data.extend(16u32.to_le_bytes());
    data.extend(0x0002_0200u32.to_le_bytes());
    data.extend(*b"\x30\x06\x06\x01\x2a\x05\0\0");
    data
}

fn kernels(dir: &Path, stub: &[u8]) -> Vec<PathBuf> {
    let generic = b"\x7fELF junk Linux version x Linux version 6.1.2-300.fc37 (mockbuild@x) \0";
    let mut all = vec![
        write(dir, "kernel-pe", stub),
        write(dir, "kernel-gzip", compress(Compression::Gzip, stub)),
        write(dir, "kernel-zstd", compress(Compression::Zstd, stub)),
        write(dir, "kernel-lz4", compress(Compression::Lz4, stub)),
        write(dir, "kernel-bzip2", compress(Compression::Bzip2, stub)),
        write(dir, "kernel-x86", x86("6.8.1-rc3+ (me@host) #1 SMP")),
        write(dir, "kernel-x86-bad", x86("6.8.1-RC3 (me@host) #1")),
        write(dir, "kernel-x86-cut", &x86("6.8")[..0x208]),
        write(dir, "kernel-generic", generic),
        write(
            dir,
            "kernel-generic-gzip",
            compress(Compression::Gzip, generic),
        ),
        write(dir, "kernel-text", "this is no kernel\n"),
        write(dir, "kernel-lz4-old", b"\x02\x21\x4c\x18 and more"),
        write(dir, "kernel-lzo", b"\x89LZO\0\r\n\x1a\n"),
        write(dir, "kernel-empty", ""),
    ];
    for (kind, type_) in [
        ("gzip", Compression::Gzip),
        ("zstd", Compression::Zstd),
        ("lz4", Compression::Lz4),
    ] {
        let payload = compress(type_, stub);
        all.push(write(
            dir,
            &format!("kernel-zboot-{kind}"),
            zboot(kind, &payload),
        ));
    }
    for kind in ["lzo", "xzkern", "none", "gzip"] {
        all.push(write(
            dir,
            &format!("kernel-zboot-{kind}-bad"),
            zboot(kind, b"data"),
        ));
    }
    let signed = signed(stub);
    all.push(write(dir, "kernel-signed", &signed));
    all.push(write(
        dir,
        "kernel-signed-gzip",
        compress(Compression::Gzip, &signed),
    ));
    // Real ones, if there are any
    let real = fs::read_dir("/lib/modules").into_iter().flatten().flatten();
    all.extend(
        real.map(|e| e.path().join("vmlinuz"))
            .filter(|p| p.is_file()),
    );
    all
}

fn hwids(dir: &Path, random: &mut Random) -> Vec<PathBuf> {
    let mut dirs = vec![dir.join("hwids-missing")];
    for i in 0..12 {
        let name = format!("hwids-{i}");
        fs::create_dir_all(dir.join(&name)).unwrap();
        for j in 0..random.below(5) {
            let ids: Vec<String> = (0..random.below(6))
                .map(|_| {
                    let b = random.bytes(16);
                    let hex: String = b.iter().map(|b| format!("{b:02x}")).collect();
                    let id = format!(
                        "\"{}-{}-{}-{}-{}\"",
                        &hex[..8],
                        &hex[8..12],
                        &hex[12..16],
                        &hex[16..20],
                        &hex[20..]
                    );
                    if random.chance(20) {
                        id.to_uppercase()
                    } else {
                        id
                    }
                })
                .collect();
            let kind = *random.pick(&["devicetree", "devicetree", "uefi-fw"]);
            let mut key = if kind == "devicetree" {
                "compatible"
            } else {
                "fwid"
            };
            if random.chance(4) {
                key = *random.pick(&["fwid", "compatible", "other"]);
            }
            let model = random.pick(&["Ünïcode 5", "ThinkPad X13s", "Laptop 7", "Laptop"]);
            let json = format!(
                "{{\"type\": \"{kind}\", \"name\": \"{model}\", \"{key}\": \"vendor,{}\", \"hwids\": [{}]}}",
                random.below(3),
                ids.join(", ")
            );
            let file = random.pick(&["a", "b/c", "b", "Z", "sub/x/y"]).to_owned();
            write(dir, &format!("{name}/{file}{j}.json"), json);
        }
        write(dir, &format!("{name}/README"), "no description");
        dirs.push(dir.join(name));
    }
    for (name, json) in [
        ("no-name", r#"{"type": "devicetree", "hwids": []}"#),
        (
            "no-target",
            r#"{"type": "devicetree", "name": "x", "hwids": []}"#,
        ),
        (
            "bad-id",
            r#"{"type": "uefi-fw", "name": "x", "fwid": "f", "hwids": ["12"]}"#,
        ),
        (
            "bad-type",
            r#"{"type": "x", "name": "x", "fwid": "f", "hwids": []}"#,
        ),
        ("no-json", "hello"),
    ] {
        write(dir, &format!("hwids-{name}/x.json"), json);
        dirs.push(dir.join(format!("hwids-{name}")));
    }
    dirs
}

/// Runs upstream's program, for what others are made of.
fn build(reference: &[String], dir: &Path, name: &str, args: &[OsString]) -> PathBuf {
    let output = dir.join(name);
    let result = Command::new(&reference[0])
        .args(&reference[1..])
        .arg("build")
        .args(args)
        .arg(format!("--output={}", output.display()))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    output
}

fn sh(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

impl Inputs {
    pub fn new(dir: &Path, reference: &[String], seed: u64) -> Self {
        let mut random = Random::new(seed ^ 0x1234);
        fs::create_dir_all(dir).unwrap();
        let linux_stub = Path::new(STUBS).join("linuxx64.efi.stub");
        let addon_stub = Path::new(STUBS).join("addonx64.efi.stub");
        let stub = fs::read(&addon_stub).unwrap();

        let mut blobs = Vec::new();
        for i in 0..12 {
            let size = *random.pick(&[1, 3, 4, 511, 512, 513, 4095, 4096, 5000, 70000]);
            let data = random.bytes(size);
            blobs.push(write(dir, &format!("blob {i}"), data));
        }
        let initrds = blobs.clone();
        blobs.push(write(dir, "blob-empty", ""));

        let texts = [
            "root=/dev/sda1 quiet\n",
            "  two   spaces\ttab\n",
            "umlaut ä 😖 \u{85} x",
            "",
            "sbat,1,x\nfoo,1\r\nbar,2\rbaz,3",
            "ID=file\nVERSION_ID=\"1 2\"\n",
        ]
        .iter()
        .enumerate()
        .map(|(i, t)| write(dir, &format!("text{i}"), t))
        .collect();

        let mut firmware = Vec::new();
        for (name, files) in [("fw one", 1), ("fw2", 1), ("fw-none", 0), ("fw-many", 2)] {
            fs::create_dir_all(dir.join(name)).unwrap();
            for i in 0..files {
                write(dir, &format!("{name}/firmware{i}.bin"), random.bytes(700));
            }
            firmware.push(dir.join(name));
        }
        firmware.push(dir.join("fw-missing"));

        let mut profiles = Vec::new();
        let mut images = Vec::new();
        for (i, text) in ["ID=one", "ID=\"two\"\nTITLE=x", "ID=three", "TITLE=none"]
            .iter()
            .enumerate()
        {
            let args = [
                format!("--profile={text}"),
                format!("--cmdline=profile {i}"),
            ];
            let mut args: Vec<OsString> = args.map(Into::into).to_vec();
            if i == 1 {
                args.push(format!("--devicetree-auto={}", dir.join("blob 1").display()).into());
                args.push("--uname=1.2.3".into());
                args.push("--os-release=ID=other".into());
            }
            profiles.push(build(reference, dir, &format!("profile{i}.efi"), &args));
        }
        images.push(build(
            reference,
            dir,
            "addon.efi",
            &["--cmdline=a b".into()],
        ));
        for i in 0..3 {
            let mut args: Vec<OsString> = vec![
                format!("--linux={}", addon_stub.display()).into(),
                format!("--initrd={}", dir.join("blob 2").display()).into(),
                "--uname=5.6.7".into(),
                format!("--cmdline=image {i}").into(),
                "--os-release=ID=x\nNAME=\"X\"".into(),
            ];
            if i > 0 {
                args.extend(
                    profiles[..=i]
                        .iter()
                        .map(|p| format!("--join-profile={}", p.display()).into()),
                );
            }
            if i > 1 {
                args.push(format!("--devicetree-auto={}", dir.join("blob 3").display()).into());
                args.push(format!("--efifw={}", dir.join("fw2").display()).into());
                let zeros = write(dir, "zeros", "\0 zero \0\0");
                args.push(format!("--section=.foo:@{}", zeros.display()).into());
            }
            images.push(build(reference, dir, &format!("image{i}.efi"), &args));
        }

        let key = dir.join("key.pem");
        let (public_key, certificate) = (dir.join("public.pem"), dir.join("certificate.pem"));
        let to = |p: &Path| p.to_str().unwrap().to_owned();
        assert!(
            sh("openssl", &["genrsa", "-out", &to(&key), "2048"])
                && sh(
                    "openssl",
                    &["rsa", "-in", &to(&key), "-pubout", "-out", &to(&public_key)]
                )
                && sh(
                    "openssl",
                    &[
                        "req",
                        "-x509",
                        "-new",
                        "-key",
                        &to(&key),
                        "-subj",
                        "/CN=Test",
                        "-out",
                        &to(&certificate),
                    ]
                ),
            "openssl cannot make keys"
        );
        let nss = dir.join("nss");
        fs::create_dir_all(&nss).unwrap();
        let has_nss = find_program("pesign").is_some()
            && sh("certutil", &["-N", "--empty-password", "-d", &to(&nss)])
            && sh(
                "efikeygen",
                &[
                    "-d",
                    &to(&nss),
                    "-S",
                    "-k",
                    "-c",
                    "CN=Test",
                    "-n",
                    "Test_Key",
                ],
            );
        Self {
            kernels: kernels(dir, &stub),
            hwids: hwids(dir, &mut random),
            dir: dir.into(),
            linux_stub,
            addon_stub,
            initrds,
            texts,
            blobs,
            splashes: splashes(dir, &mut random),
            firmware,
            profiles,
            images,
            key,
            public_key,
            certificate,
            nss: has_nss.then_some(nss),
        }
    }
}
