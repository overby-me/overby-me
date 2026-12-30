//! Command lines at random. Most of them make sense.

use std::ffi::OsString;
use std::fs;
use std::path::Path;

use crate::harness::{Case, Random, find_program};
use crate::inputs::Inputs;

/// Without real ones, which come last
const KERNELS: usize = 23;

/// The arguments of one call
#[derive(Default)]
struct Args(Vec<OsString>);

impl Args {
    fn push(&mut self, arg: impl Into<OsString>) {
        self.0.push(arg.into());
    }

    /// `--name=value` or `--name value`
    fn option(&mut self, r: &mut Random, name: &str, value: &str) {
        if r.chance(70) || value.starts_with('-') {
            self.push(format!("{name}={value}"));
        } else {
            self.push(name);
            self.push(value);
        }
    }

    fn choose(&mut self, r: &mut Random, name: &str, from: &[&str]) {
        let value = *r.pick(from);
        self.option(r, name, value);
    }

    fn file(&mut self, r: &mut Random, name: &str, from: &[std::path::PathBuf]) {
        let path = r.pick(from).display().to_string();
        self.option(r, name, &path);
    }

    /// A text, or a file with one
    fn text(&mut self, r: &mut Random, i: &Inputs, name: &str, texts: &[&str]) {
        let value = if r.chance(35) {
            format!("@{}", r.pick(&i.texts).display())
        } else {
            (*r.pick(texts)).to_owned()
        };
        self.option(r, name, &value);
    }

    fn case(self) -> Case {
        Case {
            commands: vec![self.0],
            ..Case::default()
        }
    }
}

const CMDLINES: [&str; 6] = [
    "root=/dev/sda1 quiet",
    " a  b\tc ",
    "",
    "ümlaut 😖",
    "x",
    "a=\"b c\"\nd",
];
const OS_RELEASES: [&str; 4] = ["ID=x\nVERSION_ID=1", "", "K1=V1\nK2=V2\n", "ä"];
const UNAMES: [&str; 4] = ["1.2.3", "", "6.8.0-rc1+", "x y"];
const SECTIONS: [&str; 9] = [
    ".foo:bar",
    ".foo:",
    "test:TEST TEST",
    ".long.name:x",
    "ü:x",
    ".foo",
    ".a:b:c",
    ".osrel:ID=y",
    ".sbom:{}",
];
const PROFILES: [&str; 6] = [
    "ID=main",
    "ID=other\nTITLE=\"a b\"",
    "ID='x y'z",
    "bad line\n#comment\nID=\"a\\\"b\" c",
    "",
    "TITLE=x",
];
const SBATS: [&str; 5] = [
    "sbat,1,foo\nfoo,1\nbar,2\n",
    "sbat,1,foo\n",
    "nothing",
    "",
    "sbat,\u{85}x\u{2028}y",
];

/// What an image is made of. Returns whether that is a kernel or an addon.
fn contents(r: &mut Random, i: &Inputs, a: &mut Args) -> bool {
    let kernel = r.chance(65);
    if kernel {
        // Mostly the one that works, and seldom one of many megabytes
        let real = &i.kernels[KERNELS..];
        if r.chance(5) && !real.is_empty() {
            a.file(r, "--linux", real);
        } else {
            let n = if r.chance(50) { 1 } else { KERNELS };
            a.file(r, "--linux", &i.kernels[..n]);
        }
    }
    for _ in 0..r.below(4) {
        let from = if r.chance(95) { &i.initrds } else { &i.blobs };
        a.file(r, "--initrd", from);
    }
    if r.chance(70) {
        a.text(r, i, "--cmdline", &CMDLINES);
    }
    if r.chance(60) {
        a.text(r, i, "--os-release", &OS_RELEASES);
    }
    if r.chance(60) {
        let uname = *r.pick(&UNAMES);
        a.option(r, "--uname", uname);
    }
    if r.chance(15) {
        a.file(r, "--devicetree", &i.blobs);
    }
    for _ in 0..r.below(4).saturating_sub(1) {
        a.file(r, "--devicetree-auto", &i.blobs);
    }
    if r.chance(15) {
        a.file(r, "--microcode", &i.blobs);
    }
    if r.chance(15) {
        let n = if r.chance(80) { 3 } else { i.splashes.len() };
        a.file(r, "--splash", &i.splashes[..n]);
    }
    if r.chance(10) {
        a.file(r, "--pcrpkey", &i.blobs);
    }
    if r.chance(20) {
        let from = if r.chance(85) {
            1..13
        } else {
            0..i.hwids.len()
        };
        a.file(r, "--hwids", &i.hwids[from]);
    } else if r.chance(5) {
        a.push("--hwids=");
    }
    for _ in 0..r.below(6).saturating_sub(3) {
        let n = if r.chance(85) { 2 } else { 5 };
        a.file(r, "--efifw", &i.firmware[..n]);
    }
    for _ in 0..r.below(5).saturating_sub(2) {
        let n = if r.chance(90) { 3 } else { SECTIONS.len() };
        let section = *r.pick(&SECTIONS[..n]);
        a.option(r, "--section", section);
    }
    for _ in 0..r.below(5).saturating_sub(2) {
        let n = if r.chance(90) { 2 } else { SBATS.len() };
        a.text(r, i, "--sbat", &SBATS[..n]);
    }
    if r.chance(15) {
        a.text(r, i, "--profile", &PROFILES);
    }
    for _ in 0..r.below(8).saturating_sub(5) {
        let n = if r.chance(95) { 4 } else { 1 };
        let from = if n == 4 { &i.profiles } else { &i.images };
        a.file(r, "--join-profile", from);
    }
    if r.chance(10) {
        let id = *r.pick(&["one", "two", "main", "nobody"]);
        a.option(r, "--sign-profile", id);
    }
    if r.chance(3) {
        a.file(r, "--stub", &i.images);
    } else if r.chance(20) {
        a.push(format!("--stub={}", i.linux_stub.display()));
    }
    if r.chance(5) {
        a.push("--tools=/usr/lib/systemd");
        a.push("--tools=/missing");
    }
    kernel
}

/// Predictions of PCR values, and signatures for them
fn measurements(r: &mut Random, i: &Inputs, a: &mut Args) {
    let signed = r.chance(60);
    if signed {
        for _ in 0..1 + r.below(4).saturating_sub(2) {
            a.push(format!("--pcr-private-key={}", i.key.display()));
            match r.below(3) {
                0 => a.push(format!("--pcr-public-key={}", i.public_key.display())),
                1 => a.push(format!("--pcr-certificate={}", i.certificate.display())),
                _ => {}
            }
            if r.chance(40) {
                let phases = [
                    "enter-initrd",
                    "enter-initrd enter-initrd:leave-initrd,",
                    "sysinit ready , shutdown",
                    "none",
                ];
                a.choose(r, "--phases", &phases);
            }
            if r.chance(20) {
                a.choose(r, "--policyref", &["ref", "", "initrd"]);
            }
        }
    } else if r.chance(60) {
        a.push("--policy-digest");
        a.push(if r.chance(70) {
            format!("--pcr-public-key={}", i.public_key.display())
        } else {
            format!("--pcr-certificate={}", i.certificate.display())
        });
    }
    if r.chance(25) {
        a.push("--measure");
    }
    if r.chance(30) {
        a.push("--sign-initrd-pcrs");
    }
    if r.chance(60) {
        a.choose(
            r,
            "--pcr-banks",
            &["sha256", "sha256,sha384", " sha384 sha512 ,", "", "x"],
        );
    }
    if r.chance(40) {
        a.choose(r, "--json", &["short", "pretty", "off"]);
    }
}

fn build_args(r: &mut Random, i: &Inputs, measured: usize) -> Args {
    let mut a = Args::default();
    let first = r.chance(80);
    if first {
        a.push("build");
    }
    let kernel = contents(r, i, &mut a);
    if r.chance(measured) {
        measurements(r, i, &mut a);
    }
    if !kernel || r.chance(70) {
        let name = *r.pick(&["out.efi", "sub/missing.efi", "o"]);
        let name = if r.chance(95) { "out.efi" } else { name };
        if r.chance(80) {
            a.option(r, "--output", name);
        } else {
            a.push(format!("-o{name}"));
        }
    }
    if !first {
        a.push("build");
    }
    a
}

pub fn build(r: &mut Random, i: &Inputs) -> Case {
    let mut case = build_args(r, i, 40).case();
    if r.chance(10) {
        // Signatures that somebody else makes, for an image with room for them
        case = join_pcrsig(r, i);
    }
    case
}

fn join_pcrsig(r: &mut Random, i: &Inputs) -> Case {
    let mut first = Args::default();
    first.push("build");
    first.push(format!("--linux={}", i.addon_stub.display()));
    first.push("--uname=1.2.3");
    first.push("--policy-digest");
    first.push(format!("--pcr-public-key={}", i.public_key.display()));
    first.push("--pcr-banks=sha256");
    first.push("--json=short");
    first.push("--os-release=ID=x");
    if r.chance(50) {
        first.push("--sign-initrd-pcrs");
    }
    first.push("--output=unsigned.efi");

    let mut second = Args::default();
    second.push("build");
    second.push("--join-pcrsig=unsigned.efi");
    let size = *r.pick(&[4, 700, 100_000]);
    let signature = format!(
        "{{\"sha256\": [{{\"pol\": \"x\", \"sig\": \"{}\"}}]}}",
        "s".repeat(size)
    );
    let signature = match r.below(6) {
        0 => "{\"sha1\": [], \"sha256\": []}".into(),
        1 => "{}".into(),
        2 => "no json".into(),
        _ => signature,
    };
    second.option(r, "--pcrsig", &signature);
    if r.chance(20) {
        second.push("--section=.foo:bar");
    }
    if r.chance(10) {
        second.push("--uname=1");
    }
    second.push("--output=signed.efi");
    Case {
        commands: vec![first.0, second.0],
        ..Case::default()
    }
}

pub fn sign(r: &mut Random, i: &Inputs) -> Case {
    let mut a = build_args(r, i, 20);
    a.0.retain(|a| a != "--stub=/missing");
    let mut tool = *r.pick(&["systemd-sbsign", "systemd-sbsign", "sbsign", "pesign"]);
    if (tool == "sbsign" && find_program("sbsign").is_none())
        || (tool == "pesign" && i.nss.is_none())
    {
        tool = "systemd-sbsign";
    }
    if tool != "sbsign" || r.chance(50) {
        a.push(format!("--signtool={tool}"));
    }
    if tool == "pesign" {
        a.push("--secureboot-certificate-name=Test_Key");
        let nss = i.nss.as_deref().unwrap_or(Path::new("/missing"));
        a.push(format!("--secureboot-certificate-dir={}", nss.display()));
    } else {
        a.push(format!("--secureboot-private-key={}", i.key.display()));
        a.push(format!(
            "--secureboot-certificate={}",
            i.certificate.display()
        ));
    }
    let has = |a: &Args, name: &str| a.0.iter().any(|a| a.to_string_lossy().contains(name));
    let mut told = None;
    match r.below(10) {
        0..3 => a.push("--no-sign-kernel"),
        3..6 => a.push("--sign-kernel"),
        _ if tool != "systemd-sbsign" => {}
        // Nobody knows whether real ones are signed.
        _ if has(&a, "/vmlinuz") => a.push("--sign-kernel"),
        _ if has(&a, "/kernel-signed") => told = Some("--no-sign-kernel"),
        _ => told = Some("--sign-kernel"),
    }
    if told.is_none() && r.chance(5) {
        a.push(*r.pick(&[
            "--signing-engine=pkcs11",
            "--signing-provider=pkcs11",
            "--certificate-provider=pkcs11",
            "--secureboot-private-key=",
            "--signtool=pesign",
        ]));
    }
    Case {
        timed: tool != "systemd-sbsign",
        told,
        ..a.case()
    }
}

/// Changes something in the headers of a file, where it hurts.
fn damage(r: &mut Random, data: &mut Vec<u8>) {
    let header = u32::from_le_bytes(data[60..64].try_into().unwrap()) as usize;
    let optional = header + 24;
    let sections = optional
        + usize::from(u16::from_le_bytes(
            data[header + 20..][..2].try_into().unwrap(),
        ));
    let interesting = [
        0u32,
        1,
        2,
        0x200,
        0x1000,
        0xfff,
        0x1001,
        0x7fff_ffff,
        u32::MAX,
        0x1000_0001,
        512 * 7,
    ];
    for _ in 0..1 + r.below(3) {
        let count = u16::from_le_bytes(data[header + 6..][..2].try_into().unwrap());
        match r.below(12) {
            0 => {
                let at = r.below(sections + 40 * usize::from(count));
                let end = data.len();
                data[at.min(end - 1)] = r.below(256) as u8;
            }
            1 => data[header + 6] = r.below(30) as u8,
            2..5 => {
                // One of the numbers of the optional header
                let at = optional + 4 * r.below(28);
                let mut value = *r.pick(&interesting);
                if at == optional + 36 {
                    // Ours refuses an alignment that would fill the disk with zeros.
                    value = value.min(0x1_0000);
                }
                data[at..at + 4].copy_from_slice(&value.to_le_bytes());
            }
            5..8 => {
                let at = sections + 40 * r.below(usize::from(count).max(1)) + 8 + 4 * r.below(8);
                if let Some(there) = data.get_mut(at..at + 4) {
                    let old = u32::from_le_bytes((&*there).try_into().unwrap());
                    let value = if r.chance(50) {
                        *r.pick(&interesting)
                    } else {
                        old.wrapping_add(*r.pick(&[
                            1,
                            0x200,
                            0x100,
                            0x1000,
                            u32::MAX,
                            0x400u32.wrapping_neg(),
                        ]))
                    };
                    there.copy_from_slice(&value.to_le_bytes());
                }
            }
            8 => data.truncate(r.below(data.len()).max(sections + 100)),
            9 => {
                let n = r.below(1000);
                data.extend(r.bytes(n));
            }
            10 => {
                // A table of symbols at the end, as old stubs have it
                let symbols = r.below(4);
                let at = data.len() as u32;
                data[header + 12..][..4].copy_from_slice(&at.to_le_bytes());
                data[header + 16..][..4].copy_from_slice(&(symbols as u32).to_le_bytes());
                data.extend(r.bytes(18 * symbols));
                let strings = r.below(50) as u32;
                data.extend(strings.to_le_bytes());
                data.extend(r.bytes((strings as usize).saturating_sub(4)));
            }
            _ => {
                let at = sections + 40 * r.below(usize::from(count).max(1));
                if let Some(there) = data.get_mut(at..at + 8) {
                    there.copy_from_slice(
                        r.pick(&[
                            b".profile",
                            b".sbat\0\0\0",
                            b".osrel\0\0",
                            b"\xff\0\0\0\0\0\0\0",
                            b".pcrsig\0",
                        ])
                        .as_slice(),
                    );
                }
            }
        }
    }
}

/// Stubs, kernels, profiles and images that somebody has tampered with
pub fn broken(r: &mut Random, i: &Inputs) -> Case {
    let from = match r.below(10) {
        0..3 => &i.addon_stub,
        3..6 => &i.linux_stub,
        6 => &i.profiles[1],
        n => &i.images[n - 6],
    };
    let mut data = fs::read(from).unwrap();
    damage(r, &mut data);
    let file = i
        .dir
        .join(format!("broken-{:x}-{}", r.below(1 << 30), data.len()));
    fs::write(&file, &data).unwrap();
    let file = file.display();
    let mut a = Args::default();
    match r.below(10) {
        0..6 => {
            a.push("build");
            a.push(format!("--stub={file}"));
            a.push("--cmdline=a b c");
            if r.chance(50) {
                a.push(format!("--linux={}", i.addon_stub.display()));
                a.push("--uname=1.2.3");
                a.push("--os-release=ID=x");
            }
            a.push("--output=out.efi");
        }
        6 => {
            a.push("build");
            a.push(format!("--linux={file}"));
            a.push("--uname=1.2.3");
            a.push("--os-release=ID=x");
            a.push("--output=out.efi");
        }
        7 => {
            a.push("build");
            a.push(format!("--join-profile={file}"));
            a.push("--output=out.efi");
        }
        8 => {
            a.push("inspect");
            a.push(format!("{file}"));
            a.push("--all");
        }
        _ => {
            a.push("inspect");
            a.push(format!("{file}"));
            a.push("--json=pretty");
            a.push("--all");
        }
    }
    a.case()
}

pub fn inspect(r: &mut Random, i: &Inputs) -> Case {
    let mut a = Args::default();
    a.push("inspect");
    let from: Vec<_> = i.images.iter().chain(&i.profiles).cloned().collect();
    let count = if r.chance(85) { 1 } else { r.below(3) };
    for _ in 0..count {
        let file = r.pick(&from).display().to_string();
        a.push(file);
    }
    if r.chance(5) {
        a.push("missing.efi");
    }
    if r.chance(30) {
        a.push("--all");
    }
    for _ in 0..r.below(4) {
        let sections = [
            ".cmdline:text",
            ".cmdline:binary",
            ".linux:binary",
            ".linux:text",
            ".osrel:text@osrel",
            ".foo:text",
            ".foo:binary@foo@bar",
            ".profile:text",
            ".cmdline:other",
            ".uname",
            ".missing:text@x",
        ];
        let n = if r.chance(85) { 8 } else { sections.len() };
        let section = *r.pick(&sections[..n]);
        a.option(r, "--section", section);
    }
    match r.below(4) {
        0 => a.push("--json=pretty"),
        1 => a.push("--json=short"),
        2 if r.chance(50) => a.push("-j"),
        _ => {}
    }
    a.case()
}

/// Command lines and configuration files, and what `--summary` says about them
pub fn settings(r: &mut Random, i: &Inputs) -> Case {
    let mut a = Args::default();
    if r.chance(90) {
        a.push("--summary");
    }
    let verb = *r.pick(&["build", "build", "build", "build", "genkey", "inspect", ""]);
    if !verb.is_empty() {
        a.push(verb);
    }
    if verb == "inspect" || verb.is_empty() {
        let n = if r.chance(80) { 3 } else { 6 };
        let words = ["file", "//other//file/.", "a/../b", "-", "--no such", "-1"];
        for _ in 0..1 + r.below(2) {
            a.push(*r.pick(&words[..n]));
        }
    } else if verb == "build" {
        a.push(*r.pick(&["--output=OUTPUT", "-o./x//y", "-jofile"]));
    }
    if r.chance(60) {
        let config = config(r);
        let path = i.dir.join(format!("config-{:x}", r.below(1 << 30)));
        fs::write(&path, config).unwrap();
        let path = path.display().to_string();
        match r.below(3) {
            0 => a.push(format!("-c{path}")),
            1 => {
                a.push("--config");
                a.push(path);
            }
            _ => a.push(format!("--config={path}")),
        }
    }
    let harmless = [
        "--cmdline=a  b c",
        "--os-release=K1=V1\nK2=V2",
        "--devicetree=DDDDTTTT",
        "--splash=./splash//x",
        "--pcrpkey=PATH",
        "--uname=1.2.3",
        "--stub=STUBPATH",
        "--signing-engine=ENGINE",
        "--secureboot-certificate-validity= 1_000 ",
        "--pcr-banks=SHA1,SHA256",
        "--no-sign-kernel",
        "--tools=TOOLZ///",
        "--measure",
        "--no-measure",
        "--no-sign-initrd-pcrs",
        "--efi-arch=arm",
        "--json=short",
        "-j",
        "-jo",
        "--sbat=sbat,1",
        "--sbat=@file",
        "--section=.x:@y",
        "--sign-profile=ID",
        "--profile=ID=x",
        "--join-profile=p",
        "--microcode=ucode",
        "--hwids=dir",
        "--hwids=",
        "--efifw=a",
        "--devicetree-auto=b",
        "--all",
        "--secureboot-certificate-common-name=CN \u{7f}\u{200b}ä'",
        "--uname=a text that is so long that it does not fit into a line of the summary, and that has\nseveral\nlines",
        "--section=.x:text",
        "--section=.y:binary",
        "--signtool=sbsign",
        "--signtool=pesign",
    ];
    let others = [
        "--linux=/ARG1",
        "--linux",
        "--initrd=///ARG2",
        "--initrd=/ARG3 WITH SPACE",
        "--os-release=@file",
        "--pcr-private-key=PKEY1",
        "--pcr-public-key=PKEY2",
        "--pcr-certificate=CERT",
        "--pcr-banks=a,,b",
        "--signing-provider=PROVIDER",
        "--certificate-provider=PROVIDER",
        "--secureboot-private-key=SBKEY",
        "--secureboot-certificate=SBCERT",
        "--secureboot-certificate-name=NAME",
        "--secureboot-certificate-validity=x",
        "--signtool=systemd-sbsign",
        "--signtool=x",
        "--sign-kernel",
        "--measure=yes",
        "--policy-digest",
        "--sign-initrd-pcrs",
        "--phases=enter-initrd, final",
        "--phases=",
        "--phases=x:final",
        "--policyref=x",
        "--efi-arch=x",
        "--json=x",
        "-j=x",
        "-o",
        "file",
        "-",
        "--",
        "--help=x",
        "--pcrsig={}",
        "--join-pcrsig=x",
        "--unknown",
        "--unknown=a b",
        "-x",
        "-xy z",
    ];
    for _ in 0..r.below(7) {
        let from = if r.chance(93) {
            &harmless[..]
        } else {
            &others[..]
        };
        a.push(*r.pick(from));
    }
    // What only works together
    match r.below(8) {
        0 => a.0.extend(
            [
                "--secureboot-private-key=SBKEY",
                "--secureboot-certificate=SBCERT",
                "--sign-kernel",
            ]
            .map(Into::into),
        ),
        1 => {
            a.0.extend(["--secureboot-certificate-name=NAME", "--sign-kernel"].map(Into::into))
        }
        2 => a.0.extend(
            [
                "--pcr-private-key=A",
                "--pcr-public-key=B",
                "--sign-initrd-pcrs",
                "--phases=ready",
                "--policyref=x",
            ]
            .map(Into::into),
        ),
        3 => a.0.extend(
            [
                "--pcr-certificate=A",
                "--policy-digest",
                "--sign-initrd-pcrs",
            ]
            .map(Into::into),
        ),
        _ => {}
    }
    if r.chance(3) {
        a.push(*r.pick(&["--help", "-h", "--version", "-jh"]));
    }
    Case {
        random: verb == "genkey",
        ..a.case()
    }
}

/// Lines of a configuration file, some of which are not right
fn config(r: &mut Random) -> String {
    let keys = [
        ("Linux", "LINUX"),
        ("OSRelease", "@some/path1"),
        ("Cmdline", "1 2 3\n   4 5"),
        ("Initrd", "initrd1 initrd2\n\tinitrd3"),
        ("Firmware", "dir one"),
        ("Microcode", "u"),
        ("Splash", "a//b"),
        ("DeviceTree", "x"),
        ("DeviceTreeAuto", "a b"),
        ("HWIDs", "h"),
        ("Uname", "1.2.3 # comment"),
        ("SBAT", "sbat,1"),
        ("PCRPKey", "k"),
        ("Profile", "ID=x"),
        ("PCRSig", "{}"),
        ("EFIArch", "strange"),
        ("Stub", "s"),
        ("PCRBanks", "sha512, sha1,"),
        ("SigningEngine", "e"),
        ("SigningProvider", "p"),
        ("CertificateProvider", "p"),
        ("SecureBootSigningTool", "pesign"),
        ("SecureBootPrivateKey", "k"),
        ("SecureBootCertificate", "c"),
        ("SecureBootCertificateCommonName", "cn"),
        ("SecureBootCertificateDir", "d"),
        ("SecureBootCertificateName", "n"),
        ("SecureBootCertificateValidity", "7"),
        ("SignKernel", "no"),
        ("SignInitrdPCRs", "TRUE"),
        ("SignKernel", "maybe"),
        ("SecureBootCertificateValidity", "x"),
        ("linux", "x"),
        ("Unknown", ""),
    ];
    let signature = [
        ("PCRPrivateKey", "some/path7"),
        ("PCRPublicKey", "some/path8"),
        ("PCRCertificate", "c"),
        ("Phases", "enter-initrd"),
        ("PolicyRef", "ref"),
        ("Phases", "x"),
    ];
    let mut text = String::new();
    if r.chance(10) {
        text += "# a comment\n\n";
    }
    if r.chance(10) {
        text += "[DEFAULT]\nLinux = default\nOther=1\n";
    }
    for _ in 0..1 + r.below(3) {
        let is_uki = r.chance(65);
        let header = if is_uki {
            if r.chance(95) { "[UKI]" } else { "[Other]" }
        } else {
            let headers = [
                "[PCRSignature:A]",
                "[PCRSignature:B]",
                "[PCRSignature:B] x",
                "[PCRSignature:]",
                "[PCRSignature:a:b]",
            ];
            let n = if r.chance(95) { 3 } else { 5 };
            *r.pick(&headers[..n])
        };
        if r.chance(98) {
            text += &format!("{header}\n");
        }
        // With all that a signature takes, or else it is refused.
        let complete = !is_uki && r.chance(80);
        if complete {
            text += "PCRPrivateKey = some/path7\nPCRPublicKey=some/path8\nPhases = enter-initrd\n";
        }
        for _ in 0..if complete { r.below(2) } else { r.below(6) } {
            let (key, value) = if is_uki {
                let n = if r.chance(97) {
                    keys.len() - 4
                } else {
                    keys.len()
                };
                *r.pick(&keys[..n])
            } else {
                let n = if r.chance(95) {
                    signature.len() - 1
                } else {
                    signature.len()
                };
                *r.pick(&signature[..n])
            };
            let indent = if r.chance(95) { "" } else { "  " };
            let equals = *r.pick(&[" = ", "=", "  =", "= "]);
            text += &format!("{indent}{key}{equals}{value}\n");
            if r.chance(5) {
                text += *r.pick(&[
                    "\n",
                    "# comment\n",
                    "  \n",
                    "\n",
                    "nothing\n",
                    "=x\n",
                    "  \n",
                    "; no comment\n",
                    "\n   behind an empty line\n",
                ]);
            }
        }
    }
    text
}

pub fn genkey(r: &mut Random, i: &Inputs) -> Case {
    let mut a = Args::default();
    a.push("genkey");
    let names = ["a", "b", "c", "d", "./a", "x/../a", "x/y"];
    let name = |r: &mut Random| {
        let n = if r.chance(85) { 4 } else { names.len() };
        *r.pick(&names[..n])
    };
    if r.chance(50) {
        let key = name(r);
        a.option(r, "--secureboot-private-key", key);
        let certificate = name(r);
        a.option(r, "--secureboot-certificate", certificate);
        if r.chance(40) {
            let common = [
                "ukify test key",
                "ünïcode",
                "",
                &"x".repeat(64),
                &"ä".repeat(33),
            ];
            a.choose(r, "--secureboot-certificate-common-name", &common);
        }
        if r.chance(40) {
            let days = *r.pick(&["1", "0", "20000", "-1", "9999999"]);
            a.option(r, "--secureboot-certificate-validity", days);
        }
    }
    let (groups, public) = (r.below(3), r.chance(80));
    for _ in 0..groups {
        let key = name(r);
        a.option(r, "--pcr-private-key", key);
        if public {
            let key = name(r);
            a.option(r, "--pcr-public-key", key);
        }
    }
    if r.chance(10) {
        a.push(format!("--pcr-private-key={}", i.key.display()));
    }
    Case {
        random: true,
        ..a.case()
    }
}

/// 60-ukify.install, with what kernel-install tells it
pub fn plugin(r: &mut Random, i: &Inputs) -> Case {
    const MACHINE_ID: &str = "3e0484f3634a418b8e6a39e8828b03e3";
    let mut a = Args::default();
    let verb = if r.chance(95) { "add" } else { "remove" };
    a.push(verb);
    a.push("1.2.3");
    a.push("@/boot/token/1.2.3");
    if r.chance(95) {
        let n = if r.chance(80) { 1 } else { KERNELS };
        let kernel = r.pick(&i.kernels[..n]).display().to_string();
        a.push(kernel);
        for _ in 0..r.below(3) {
            let initrd = r.pick(&i.initrds).display().to_string();
            a.push(initrd);
        }
    } else {
        a.0.truncate(r.below(4));
        if r.chance(30) {
            a.push(*r.pick(&["--version", "--help", "--foo", "--"]));
        }
    }

    let mut files = vec![
        ("staging/other", String::new()),
        ("conf/other", String::new()),
    ];
    let mut add = |r: &mut Random, chance: usize, name, contents: &[&str]| {
        if r.chance(chance) {
            files.push((name, (*r.pick(contents)).to_owned()));
        }
    };
    for name in [
        "staging/microcode",
        "staging/microcode-2",
        "staging/initrd",
        "staging/initrd-2",
    ] {
        add(r, 25, name, &["staged", "x"]);
    }
    add(
        r,
        60,
        "conf/cmdline",
        &[
            "opt1\n# comment\nopt2\n",
            "a  b\u{85}c\n #d",
            "",
            "@/x",
            "systemd.machine_id=x",
        ],
    );
    let n = if r.chance(90) { 1 } else { 4 };
    add(
        r,
        30,
        "conf/devicetree",
        &["x.dtb\n", "", " \n", "missing.dtb"][..n],
    );
    add(r, 95, "conf/x.dtb", &["DTB"]);
    let n = if r.chance(90) { 5 } else { 7 };
    let configs = [
        "",
        "[UKI]\n#Cmdline=x\n",
        "[UKI]\nCmdline=from the file\nUname=x\nInitrd=/dev/null\n",
        "[UKI]\nCmdline=\nSBAT=sbat,1,x\n",
        "[DEFAULT]\nCmdline=y\n[UKI]\nOSRelease=ID=z\n",
        "no configuration",
        "[UKI]\nSignKernel=x\n",
    ];
    add(r, 60, "conf/uki.conf", &configs[..n]);

    let mut env = Vec::new();
    let mut set = |r: &mut Random, chance: usize, name, values: &[&str]| {
        if r.chance(chance) {
            env.push((name, (*r.pick(values)).to_owned()));
        }
    };
    set(r, 98, "KERNEL_INSTALL_STAGING_AREA", &["@/staging"]);
    set(r, 98, "KERNEL_INSTALL_MACHINE_ID", &[MACHINE_ID]);
    set(r, 98, "KERNEL_INSTALL_ENTRY_TOKEN", &["token", MACHINE_ID]);
    set(r, 97, "KERNEL_INSTALL_CONF_ROOT", &["@/conf"]);
    let layouts = if r.chance(95) {
        &["uki"][..]
    } else {
        &["bls", ""]
    };
    set(r, 99, "KERNEL_INSTALL_LAYOUT", layouts);
    set(r, 90, "KERNEL_INSTALL_VERBOSE", &["0", "1", "1", "x"]);
    set(
        r,
        20,
        "KERNEL_INSTALL_UKI_GENERATOR",
        &["ukify", "ukify", "", "other"],
    );
    set(
        r,
        20,
        "KERNEL_INSTALL_IMAGE_TYPE",
        &["pe", "unknown", "uki"],
    );
    let stub = i.linux_stub.display().to_string();
    set(r, 50, "KERNEL_INSTALL_BOOT_STUB", &[&stub]);
    Case {
        plugin: Some(env),
        files,
        ..a.case()
    }
}
