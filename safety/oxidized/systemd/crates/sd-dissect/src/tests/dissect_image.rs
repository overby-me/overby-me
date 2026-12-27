use super::*;
use sd_basic::architecture::{ARCHITECTURE_SECONDARY, native_architecture};
use sd_basic::gpt::{
    GPT_PARTITION_TYPE_TABLE, PartitionDesignator as P, SD_GPT_FLAG_GROWFS, SD_GPT_FLAG_NO_AUTO,
    SD_GPT_FLAG_READ_ONLY, SD_GPT_LINUX_GENERIC,
};
use sd_basic::image_policy::image_policy_from_string;
use sd_basic::mount_options::MountOptions;
use std::path::PathBuf;

const MIB: u64 = 1024 * 1024;

#[test]
fn image_filters() {
    let parse = |s: &str| image_filter_parse(s);
    assert_eq!(parse(""), Ok(None));
    let f = parse("usr=foox?:root=kn*arz:home=wumpi").unwrap().unwrap();
    let pattern = |d: P| f.pattern[d as usize].as_deref();
    assert_eq!(
        (pattern(P::Root), pattern(P::Usr), pattern(P::Home)),
        (Some("kn*arz"), Some("foox?"), Some("wumpi"))
    );
    for s in [
        "usr=foox?:root=kn*arz:home=wumpi:schlumpf=smurf",
        ":",
        "::",
        "-",
        "root=knuff:root=knuff",
    ] {
        assert_eq!(parse(s), Err(Errno::EINVAL), "{s}");
    }

    let test =
        |s: &str, d, label| image_filter_test(parse(s).unwrap().as_ref(), Some(d), Some(label));
    for (filter, d, yes, no) in [
        ("", P::Root, &["foo"][..], &[][..]),
        ("usr=250", P::Usr, &["250"], &["251", ""]),
        ("usr=250", P::Root, &["anything"], &[]),
        // Verity partitions follow their data.
        ("usr=250", P::UsrVerity, &["250"], &["251"]),
        ("usr=250", P::UsrVeritySig, &["250"], &["251"]),
        ("root=A", P::RootVerity, &["A"], &["B"]),
        ("root=A", P::RootVeritySig, &["A"], &["B"]),
        ("root=A", P::Home, &["anything"], &[]),
        ("usr=25*", P::UsrVerity, &["250", "259"], &["260"]),
        // Unless there is something for them, and not the other way around.
        ("usr=250:usr-verity=999", P::Usr, &["250"], &["999"]),
        ("usr=250:usr-verity=999", P::UsrVerity, &["999"], &["250"]),
        (
            "usr=250:usr-verity=999",
            P::UsrVeritySig,
            &["250"],
            &["999"],
        ),
        (
            "usr=250:usr-verity-sig=777",
            P::UsrVeritySig,
            &["777"],
            &["250"],
        ),
        (
            "usr=250:usr-verity-sig=777",
            P::UsrVerity,
            &["250"],
            &["777"],
        ),
        ("usr-verity=999", P::Usr, &["anything"], &[]),
    ] {
        assert!(
            yes.iter().all(|l| test(filter, d, l)) && !no.iter().any(|l| test(filter, d, l)),
            "{filter} {d}"
        );
    }
}

/// `crc32()` of GPT, slow but short.
fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |c, b| {
        (0..8).fold(c ^ u32::from(*b), |c, _| {
            if c & 1 != 0 {
                c >> 1 ^ 0xedb8_8320
            } else {
                c >> 1
            }
        })
    })
}

fn guid(id: Id128) -> [u8; 16] {
    let mut b = id.bytes;
    b[0..4].reverse();
    b[4..6].reverse();
    b[6..8].reverse();
    b
}

fn kind(d: P, arch: Option<Architecture>) -> Id128 {
    GPT_PARTITION_TYPE_TABLE
        .iter()
        .find(|t| t.designator == Some(d) && (arch.is_none() || t.arch == arch))
        .unwrap()
        .uuid
}

fn native(d: P) -> Id128 {
    kind(d, Some(native_architecture()))
}

struct Part<'a> {
    kind: Id128,
    uuid: Id128,
    flags: u64,
    label: &'a str,
    contents: Vec<u8>,
}

fn part(kind: Id128, label: &str) -> Part<'_> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut uuid = [0x11; 16];
    uuid[..8].copy_from_slice(&n.to_be_bytes());
    Part {
        kind,
        uuid: Id128::from_bytes(uuid),
        flags: 0,
        label,
        contents: Vec::new(),
    }
}

struct Image(PathBuf);

impl Drop for Image {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Image {
    fn new(name: &str, data: &[u8]) -> Self {
        let path =
            std::env::temp_dir().join(format!("test-dissect-{}-{name}.raw", std::process::id()));
        std::fs::write(&path, data).unwrap();
        Self(path)
    }

    /// A GPT with one MiB per partition.
    fn gpt(name: &str, parts: &[Part]) -> Self {
        const ENTRIES: usize = 128;
        let sectors = (parts.len() as u64 + 2) * MIB / 512;
        let mut data = vec![0u8; (sectors * 512) as usize];
        data[446 + 4] = 0xee;
        data[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        data[446 + 12..446 + 16].copy_from_slice(&(sectors as u32 - 1).to_le_bytes());
        data[510..512].copy_from_slice(&[0x55, 0xaa]);

        let mut entries = vec![0u8; ENTRIES * 128];
        for (i, p) in parts.iter().enumerate() {
            let e = &mut entries[i * 128..][..128];
            let start = (i as u64 + 1) * MIB / 512;
            e[..16].copy_from_slice(&guid(p.kind));
            e[16..32].copy_from_slice(&guid(p.uuid));
            e[32..40].copy_from_slice(&start.to_le_bytes());
            e[40..48].copy_from_slice(&(start + MIB / 512 - 1).to_le_bytes());
            e[48..56].copy_from_slice(&p.flags.to_le_bytes());
            for (j, c) in p.label.encode_utf16().enumerate() {
                e[56 + j * 2..][..2].copy_from_slice(&c.to_le_bytes());
            }
            data[(start * 512) as usize..][..p.contents.len()].copy_from_slice(&p.contents);
        }
        let mut h = [0u8; 92];
        h[..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        for (at, v) in [
            (24, 1),
            (32, sectors - 1),
            (40, 34),
            (48, sectors - 34),
            (72, 2),
        ] {
            h[at..at + 8].copy_from_slice(&u64::to_le_bytes(v));
        }
        h[56..72].copy_from_slice(&[7; 16]);
        h[80..84].copy_from_slice(&(ENTRIES as u32).to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&crc32(&entries).to_le_bytes());
        let crc = crc32(&h);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        data[512..512 + 92].copy_from_slice(&h);
        data[1024..1024 + entries.len()].copy_from_slice(&entries);
        Self::new(name, &data)
    }

    fn path(&self) -> &str {
        self.0.to_str().unwrap()
    }

    fn dissect(&self, flags: DissectImageFlags) -> Result<DissectedImage> {
        dissect_image_file(self.path(), None, None, None, None, flags)
    }

    fn with_verity(&self, v: &VeritySettings) -> Result<DissectedImage> {
        dissect_image_file(
            self.path(),
            Some(v),
            None,
            None,
            None,
            DissectImageFlags::empty(),
        )
    }

    fn with_policy(&self, policy: &str) -> Result<DissectedImage> {
        let policy = image_policy_from_string(policy, false).unwrap();
        dissect_image_file(
            self.path(),
            None,
            None,
            Some(&policy),
            None,
            DissectImageFlags::empty(),
        )
    }
}

fn found(m: &DissectedImage) -> Vec<(P, u32)> {
    P::ALL
        .iter()
        .filter(|d| m.partition(**d).found)
        .map(|d| (*d, m.partition(*d).partno.unwrap()))
        .collect()
}

const SQUASHFS: &[u8] = b"hsqs\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x04\0\0\0";

/// The table of upstream's test-loop-util, for the part of it that does not take privileges.
#[test]
fn partitions_are_found_by_their_type() {
    let mut home = part(kind(P::Home, None), "");
    home.flags = SD_GPT_FLAG_READ_ONLY | SD_GPT_FLAG_GROWFS;
    let mut srv = part(kind(P::Srv, None), "");
    srv.flags = SD_GPT_FLAG_NO_AUTO;
    let mut root = part(native(P::Root), "root");
    root.flags = SD_GPT_FLAG_GROWFS;
    root.contents = SQUASHFS.to_vec();
    root.contents.resize(200, 0);
    let root_uuid = root.uuid;
    let esp = part(kind(P::Esp, None), "");
    let parts = [
        esp,
        part(kind(P::Xbootldr, None), ""),
        part(kind(P::Swap, None), ""),
        root,
        home,
        srv,
    ];
    let i = Image::gpt("types", &parts);
    let options = {
        let mut o = MountOptions::default();
        o.set(P::Root, Some("ro,x".into()));
        o
    };
    let m = dissect_image_file(
        i.path(),
        None,
        Some(&options),
        None,
        None,
        DissectImageFlags::empty(),
    )
    .unwrap();
    assert_eq!(
        found(&m),
        [
            (P::Root, 4),
            (P::Home, 5),
            (P::Esp, 1),
            (P::Xbootldr, 2),
            (P::Swap, 3)
        ]
    );
    let p = m.partition(P::Root);
    assert_eq!((p.offset, p.size, p.uuid), (4 * MIB, MIB, root_uuid));
    assert_eq!(p.node.as_deref(), Some(format!("{}4", i.path()).as_str()));
    assert_eq!(
        (p.label.as_deref(), p.mount_options.as_deref()),
        (Some("root"), Some("ro,x"))
    );
    // squashfs cannot be written to, whatever the flags say.
    assert_eq!(
        (p.fstype.as_deref(), p.rw, p.growfs),
        (Some("squashfs"), false, false)
    );
    let p = m.partition(P::Home);
    assert_eq!((p.fstype.as_deref(), p.rw, p.growfs), (None, false, false));
    assert_eq!(m.partition(P::Esp).fstype.as_deref(), Some("vfat"));
    assert_eq!(
        dissected_image_architecture(&m),
        Some(native_architecture())
    );
    assert_eq!(
        m.image_name.as_deref(),
        Some(i.0.file_stem().unwrap().to_str().unwrap())
    );
    assert!(!m.single_file_system && m.sector_size == 512);
    assert_eq!(
        probe_partition_table(std::os::fd::AsFd::as_fd(
            &std::fs::File::open(&i.0).unwrap()
        )),
        Ok(Some("gpt".into()))
    );
}

#[test]
fn the_newest_version_for_this_machine_is_used() {
    let mut parts = vec![
        part(native(P::Root), "os_9"),
        part(native(P::Root), "os_10"),
        part(native(P::Root), "os_1"),
        part(native(P::Root), "_empty"),
        part(kind(P::Home, None), "z"),
        part(kind(P::Home, None), "zz"),
    ];
    if let Some(a) = ARCHITECTURE_SECONDARY {
        parts.push(part(kind(P::Root, Some(a)), "os_11"));
    }
    let i = Image::gpt("versions", &parts);
    assert_eq!(
        found(&i.dissect(DissectImageFlags::empty()).unwrap()),
        [(P::Root, 2), (P::Home, 5)]
    );
    let filter = image_filter_parse("root=os_?").unwrap();
    let m = dissect_image_file(
        i.path(),
        None,
        None,
        None,
        filter.as_ref(),
        DissectImageFlags::empty(),
    )
    .unwrap();
    assert_eq!(found(&m), [(P::Root, 1), (P::Home, 5)]);
}

#[test]
fn a_generic_partition_is_the_root_if_there_is_only_one() {
    let generic = || part(SD_GPT_LINUX_GENERIC, "");
    let one = Image::gpt("generic", &[generic()]);
    assert_eq!(
        one.dissect(DissectImageFlags::empty()).err(),
        Some(Errno::ENOMSG)
    );
    assert_eq!(
        found(&one.dissect(DissectImageFlags::ALLOW_EMPTY).unwrap()),
        []
    );
    assert_eq!(
        one.dissect(DissectImageFlags::REQUIRE_ROOT).err(),
        Some(Errno::ENXIO)
    );
    let m = one
        .dissect(DissectImageFlags::GENERIC_ROOT | DissectImageFlags::REQUIRE_ROOT)
        .unwrap();
    assert_eq!(found(&m), [(P::Root, 1)]);
    let two = Image::gpt("generic2", &[generic(), generic()]);
    assert_eq!(
        two.dissect(DissectImageFlags::GENERIC_ROOT).err(),
        Some(Errno::ENOTUNIQ)
    );
}

#[test]
fn a_file_system_without_partitions() {
    let mut data = SQUASHFS.to_vec();
    data.resize(8 * MIB as usize, 0);
    let i = Image::new("naked", &data);
    assert_eq!(
        i.dissect(DissectImageFlags::empty()).err(),
        Some(Errno::ENOPKG)
    );
    assert_eq!(
        i.dissect(DissectImageFlags::GPT_ONLY).err(),
        Some(Errno::ENOPKG)
    );
    let m = i.dissect(DissectImageFlags::GENERIC_ROOT).unwrap();
    let p = m.partition(P::Root);
    assert!(m.single_file_system && p.found && p.partno.is_none() && !p.rw);
    assert_eq!(
        (p.fstype.as_deref(), p.node.as_deref()),
        (Some("squashfs"), Some(i.path()))
    );
    // With hashes from elsewhere
    let mut v = VeritySettings {
        root_hash: vec![1; 32],
        data_path: Some("/x".into()),
        ..Default::default()
    };
    let flags = DissectImageFlags::NO_PARTITION_TABLE;
    let m = dissect_image_file(i.path(), Some(&v), None, None, None, flags).unwrap();
    assert!(m.has_verity && m.verity_ready && m.verity_sig_ready && !m.has_verity_sig);
    assert!(dissected_image_verity_ready(&m, P::Root) && !dissected_image_verity_ready(&m, P::Usr));
    v.designator = Some(P::Usr);
    assert!(
        !dissect_image_file(i.path(), Some(&v), None, None, None, flags)
            .unwrap()
            .verity_ready
    );
    // Something that looks like two things is neither.
    data[0x8001..0x8006].copy_from_slice(b"CD001");
    data[1024 + 56..1024 + 58].copy_from_slice(&[0x53, 0xef]);
    data[1024 + 96] = 0x40;
    let i = Image::new("ambiguous", &data);
    assert_eq!(
        i.dissect(DissectImageFlags::GENERIC_ROOT).err(),
        Some(Errno::ENOPKG)
    );
}

fn verity_parts(root_hash: &[u8; 32], signature_for: &[u8; 32]) -> [Part<'static>; 3] {
    let mut data = part(native(P::Usr), "u");
    data.uuid = Id128::from_bytes(root_hash[..16].try_into().unwrap());
    let mut hashes = part(native(P::UsrVerity), "u");
    hashes.uuid = Id128::from_bytes(root_hash[16..].try_into().unwrap());
    let mut sig = part(native(P::UsrVeritySig), "u");
    let hex = sd_basic::hexdecoct::hexmem(signature_for);
    sig.contents = format!("{{\"rootHash\":\"{hex}\",\"signature\":\"{}\"}}", "c2ln").into_bytes();
    [data, hashes, sig]
}

#[test]
fn verity_partitions_belong_to_their_root_hash() {
    let hash: [u8; 32] = std::array::from_fn(|i| i as u8 + 1);
    let i = Image::gpt("verity", &verity_parts(&hash, &hash));

    // They are of no interest if verity is not.
    let m = i.dissect(DissectImageFlags::empty()).unwrap();
    assert_eq!(found(&m), [(P::Usr, 1)]);

    let mut v = VeritySettings::default();
    let mut m = i.with_verity(&v).unwrap();
    assert_eq!(
        found(&m),
        [(P::Usr, 1), (P::UsrVerity, 2), (P::UsrVeritySig, 3)]
    );
    assert!(m.has_verity && m.has_verity_sig && !m.verity_ready && m.partition(P::Usr).rw);
    assert_eq!(
        m.partition(P::UsrVerity).fstype.as_deref(),
        Some("DM_verity_hash")
    );
    let f = std::fs::File::open(&i.0).unwrap();
    let fd = std::os::fd::AsFd::as_fd(&f);
    assert_eq!(
        dissected_image_load_verity_sig_partition(&mut m, fd, &mut v),
        Ok(true)
    );
    let expected = VeritySettings {
        root_hash: hash.into(),
        root_hash_sig: b"sig".into(),
        designator: Some(P::Usr),
        data_path: None,
    };
    assert_eq!(v, expected);
    assert!(m.verity_ready && m.verity_sig_ready && !m.partition(P::Usr).rw);
    assert!(
        dissected_image_verity_ready(&m, P::Usr) && dissected_image_verity_sig_ready(&m, P::Usr)
    );
    assert_eq!(
        dissected_image_load_verity_sig_partition(&mut m, fd, &mut v),
        Ok(false)
    );

    // The UUIDs alone are good for a guess.
    let mut v = VeritySettings::default();
    let mut m = i.with_verity(&v).unwrap();
    assert_eq!(
        dissected_image_guess_verity_roothash(&mut m, &mut v),
        Ok(true)
    );
    assert_eq!(
        (v.root_hash.as_slice(), v.designator),
        (&hash[..], Some(P::Usr))
    );

    // Known from the start
    v.root_hash_sig = b"x".into();
    let m = i.with_verity(&v).unwrap();
    assert!(m.verity_ready && m.verity_sig_ready && !m.partition(P::Usr).rw);
    v.designator = Some(P::Root);
    assert_eq!(i.with_verity(&v).err(), Some(Errno::EADDRNOTAVAIL));
    let other = VeritySettings {
        root_hash: vec![9; 32],
        designator: Some(P::Usr),
        ..Default::default()
    };
    assert_eq!(i.with_verity(&other).err(), Some(Errno::EADDRNOTAVAIL));
    let short = VeritySettings {
        root_hash: vec![9; 8],
        ..Default::default()
    };
    assert_eq!(i.with_verity(&short).err(), Some(Errno::EINVAL));
    let outside = VeritySettings {
        data_path: Some("/x".into()),
        ..Default::default()
    };
    assert_eq!(i.with_verity(&outside).err(), Some(Errno::EBADR));

    // A signature for something else
    let i = Image::gpt("verity2", &verity_parts(&hash, &[5; 32]));
    let v = VeritySettings {
        root_hash: hash.into(),
        designator: Some(P::Usr),
        ..Default::default()
    };
    let m = i.with_verity(&v).unwrap();
    assert_eq!(found(&m), [(P::Usr, 1), (P::UsrVerity, 2)]);
}

#[test]
fn inconsistent_images_are_refused() {
    let v = VeritySettings::default();
    let errno = |name, parts: &[Part]| Image::gpt(name, parts).with_verity(&v).err();
    assert_eq!(
        errno("bad1", &[part(native(P::RootVerity), "")]),
        Some(Errno::EADDRNOTAVAIL)
    );
    assert_eq!(
        errno(
            "bad2",
            &[
                part(native(P::Root), ""),
                part(native(P::RootVeritySig), "")
            ]
        ),
        Some(Errno::EADDRNOTAVAIL)
    );
    let both = [P::Root, P::RootVerity, P::Usr, P::UsrVerity].map(|d| part(native(d), ""));
    assert_eq!(errno("bad3", &both), Some(Errno::ENOTUNIQ));
    let split = [P::Root, P::RootVerity, P::Usr].map(|d| part(native(d), ""));
    assert_eq!(errno("bad4", &split), Some(Errno::EADDRNOTAVAIL));
    if let Some(a) = ARCHITECTURE_SECONDARY {
        assert_eq!(
            errno(
                "bad5",
                &[part(native(P::Root), ""), part(kind(P::Usr, Some(a)), "")]
            ),
            Some(Errno::EREMOTE)
        );
    }
}

#[test]
fn policies() {
    let i = Image::gpt(
        "policy",
        &[part(native(P::Root), ""), part(kind(P::Home, None), "")],
    );
    assert_eq!(
        found(
            &i.with_policy("root=unprotected:home=unused+absent")
                .unwrap()
        ),
        [(P::Root, 1)]
    );
    assert_eq!(
        i.with_policy("root=unprotected:home=absent").err(),
        Some(Errno::ERFKILL)
    );
    assert_eq!(
        i.with_policy("root=verity:=ignore").err(),
        Some(Errno::ERFKILL)
    );
    assert_eq!(
        i.with_policy("root=encrypted:=ignore").err(),
        Some(Errno::ERFKILL)
    );
    assert_eq!(
        i.with_policy("root=unprotected+read-only-on:=ignore").err(),
        Some(Errno::ERFKILL)
    );
    assert_eq!(
        i.with_policy("root=unprotected:srv=unprotected:home=ignore")
            .err(),
        Some(Errno::ERFKILL)
    );
    // A policy that names the file system is believed.
    let m = i.with_policy("root=unprotected+ext4:=ignore").unwrap();
    assert_eq!(m.partition(P::Root).fstype.as_deref(), Some("ext4"));
}

#[test]
fn integrity_of_luks() {
    let luks = |segments: &str| {
        let mut b = b"LUKS\xba\xbe\0\x02".to_vec();
        b.extend_from_slice(&0x4000u64.to_be_bytes());
        b.resize(0x1000, 0);
        b.extend_from_slice(format!("{{\"segments\":{segments}}}").as_bytes());
        b
    };
    let image = |name, segments: &str| {
        let mut p = part(native(P::Root), "");
        p.contents = luks(segments);
        Image::gpt(name, &[p])
    };
    let i = image("luks1", r#"{"0":{"integrity":{"type":"hmac(sha256)"}}}"#);
    let m = i
        .with_policy("root=encryptedwithintegrity:=ignore")
        .unwrap();
    assert!(m.encrypted && m.partition(P::Root).fstype.as_deref() == Some("crypto_LUKS"));
    assert_eq!(
        i.with_policy("root=encrypted:=ignore").err(),
        Some(Errno::ERFKILL)
    );
    let i = image(
        "luks2",
        r#"{"0":{"integrity":{"type":"hmac(sha256)"}},"1":{}}"#,
    );
    assert_eq!(
        i.with_policy("root=encryptedwithintegrity:=ignore").err(),
        Some(Errno::ERFKILL)
    );
    let mut m = i.with_policy("root=encrypted:=ignore").unwrap();
    let mut decrypt = |passphrase, policy| {
        let policy = image_policy_from_string(policy, false).unwrap();
        let flags = DissectImageFlags::empty();
        dissected_image_decrypt(&mut m, None, passphrase, None, Some(&policy), flags)
    };
    assert_eq!(decrypt(None, "*"), Err(Errno::ENOKEY));
    assert_eq!(decrypt(Some("x"), "root=unprotected"), Err(Errno::ERFKILL));
}

#[test]
fn settings_next_to_the_image() {
    let i = Image::new("settings", b"");
    let base = i.path().strip_suffix(".raw").unwrap().to_owned();
    let hex = "00".repeat(31) + "ff";
    let load = |v: VeritySettings, a: Option<&str>, b: Option<&str>| {
        let mut v = v;
        verity_settings_load(&mut v, i.path(), a, b).map(|r| (r, v))
    };
    let none = VeritySettings::default();
    assert_eq!(load(none.clone(), None, None), Ok((true, none.clone())));
    assert_eq!(
        load(none.clone(), Some("/idontexist"), None),
        Err(Errno::ENOENT)
    );

    let _files = [".usrhash", ".usrhash.p7s", ".verity"].map(|s| {
        let path = PathBuf::from(format!("{base}{s}"));
        std::fs::write(
            &path,
            if s == ".usrhash" {
                format!("{hex}\n")
            } else {
                "x".into()
            },
        )
        .unwrap();
        Image(path)
    });
    let (_, v) = load(none.clone(), None, None).unwrap();
    assert_eq!(
        (v.designator, v.root_hash.len(), v.root_hash[31]),
        (Some(P::Usr), 32, 0xff)
    );
    assert_eq!(
        (v.root_hash_sig.as_slice(), v.data_path.clone()),
        (&b"x"[..], Some(format!("{base}.verity")))
    );
    // What is set stays, and root is not looked up from the files for /usr.
    let set = VeritySettings {
        root_hash: vec![1; 32],
        designator: Some(P::Root),
        ..Default::default()
    };
    let (_, v) = load(set.clone(), None, None).unwrap();
    assert_eq!(
        (v.root_hash, v.root_hash_sig.len(), v.designator),
        (set.root_hash, 0, Some(P::Root))
    );
    let (_, v) = load(
        none.clone(),
        Some(&format!("{base}.usrhash")),
        Some(&format!("{base}.verity")),
    )
    .unwrap();
    assert_eq!(
        (v.root_hash.len(), v.root_hash_sig.len(), v.designator),
        (32, 1, Some(P::Root))
    );
    let mut v = none.clone();
    assert_eq!(
        verity_settings_load(&mut v, "/dev/sda", None, None),
        Ok(false)
    );
}

#[test]
fn mount_options_per_partition() {
    let s = |d, t, rw, discard| partition_pick_mount_options_as_string(d, t, rw, discard);
    assert_eq!(s(P::Root, Some("ext4"), true, false), "rw,nodev,suid,exec");
    assert_eq!(
        s(P::Root, Some("ext4"), false, true),
        "norecovery,discard,ro,nodev,suid,exec"
    );
    assert_eq!(
        s(P::Tmp, Some("xfs"), true, true),
        "discard,rw,nodev,nosuid,exec"
    );
    assert_eq!(
        s(P::Esp, None, true, false),
        "fmask=0177,dmask=0077,rw,nodev,nosuid,noexec,nosymfollow"
    );
}

#[test]
fn names_of_images() {
    let name = |p: &str| dissected_image_name_from_path(p).unwrap();
    assert_eq!(name("/x/foo_1.raw").as_deref(), Some("foo_1"));
    assert_eq!(name("/x/foo.sysext.raw.xz").as_deref(), Some("foo"));
    assert_eq!(name("/x/.raw"), None);
}
