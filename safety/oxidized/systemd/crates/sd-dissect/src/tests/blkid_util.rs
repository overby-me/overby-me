use super::*;
use std::io::{Seek, Write};
use std::os::fd::AsFd;

/// A sparse file with some pieces of data in it.
fn image(size: u64, pieces: &[(u64, &[u8])]) -> std::fs::File {
    let fd = sd_basic::memfd_util::memfd_new(Some("image")).unwrap();
    let mut f = std::fs::File::from(fd);
    f.set_len(size).unwrap();
    for (at, data) in pieces {
        f.seek(std::io::SeekFrom::Start(*at)).unwrap();
        f.write_all(data).unwrap();
    }
    f
}

fn kind(f: &std::fs::File, types: Option<&[&str]>) -> Result<Option<&'static str>> {
    Ok(Probe::new(f.as_fd(), 0, 0)?
        .superblock(types)?
        .map(|s| s.kind))
}

const MIB: u64 = 1024 * 1024;
const SQUASHFS: &[u8] = b"hsqs\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x04\0\0\0";

#[test]
fn checksums_have_the_values_of_their_specifications() {
    assert_eq!(!crc(&CRC32, !0, b"123456789"), 0xcbf4_3926);
    assert_eq!(!crc(&CRC32C, !0, b"123456789"), 0xe306_9283);
    assert_eq!(xxh64(b""), 0xef46_db37_51d8_e999);
    assert_eq!(xxh64(b"a"), 0xd24e_c4f1_a98c_6e5b);
    assert_eq!(
        xxh64(b"Nobody inspects the spammish repetition"),
        0xfbce_a83c_8a37_8bf1
    );
}

#[test]
fn two_file_systems_are_ambiguous() {
    let iso: (u64, &[u8]) = (0x8001, b"CD001");
    let f = image(4 * MIB, &[(0, SQUASHFS)]);
    assert_eq!(kind(&f, None), Ok(Some("squashfs")));
    assert_eq!(kind(&f, Some(&["ext4", "swap"])), Ok(None));
    let f = image(4 * MIB, &[(0, SQUASHFS), iso]);
    assert_eq!(kind(&f, None), Err(Errno::EUCLEAN));
    assert_eq!(kind(&f, Some(&["squashfs"])), Ok(Some("squashfs")));
    // On a floppy the first one is good enough.
    let f = image(MIB, &[(0, SQUASHFS), iso]);
    assert_eq!(kind(&f, None), Ok(Some("iso9660")));
}

#[test]
fn encryption_ends_the_search() {
    let mut luks = b"LUKS\xba\xbe\0\x01".to_vec();
    luks.resize(168, 0);
    luks.extend_from_slice(b"0b41c7b0-5c4c-4232-9bbe-4e29e5bde682");
    let f = image(4 * MIB, &[(0, &luks), (0x8001, b"CD001")]);
    let sb = Probe::new(f.as_fd(), 0, 0)
        .unwrap()
        .superblock(None)
        .unwrap()
        .unwrap();
    assert_eq!((sb.kind, sb.usage), ("crypto_LUKS", Usage::Crypto));
    assert_eq!(
        sb.uuid,
        Some(Id128::make("0b41c7b05c4c42329bbe4e29e5bde682"))
    );
}

#[test]
fn a_part_of_an_image_is_probed_like_a_device() {
    let f = image(4 * MIB, &[(MIB, SQUASHFS)]);
    let probe = |offset, size| {
        Ok::<_, Errno>(
            Probe::new(f.as_fd(), offset, size)?
                .superblock(None)?
                .map(|s| s.kind),
        )
    };
    assert_eq!(probe(0, 0), Ok(None));
    assert_eq!(probe(MIB, 0), Ok(Some("squashfs")));
    assert_eq!(probe(MIB, 2048), Ok(Some("squashfs")));
    assert_eq!(probe(MIB, 1024), Ok(None));
    assert_eq!(probe(5 * MIB, 0), Ok(None));
    assert_eq!(probe(u64::MAX, 0), Ok(None));
    assert_eq!(probe(MIB, 4 * MIB), Err(Errno::EINVAL));
}

/// Compares with blkid(8): `$SD_DISSECT_TEST_IMAGES` is a directory of images, with their names, "ambiguous" or "ok", and
/// `TYPE=`, `USAGE=`, `UUID=`, `PTTYPE=` and `PTUUID=` of `blkid -p` in `expected.tsv`. See unit-tests/images.nu.
#[test]
#[ignore = "needs a directory of images"]
fn same_results_as_blkid() {
    let dir = std::path::PathBuf::from(std::env::var("SD_DISSECT_TEST_IMAGES").unwrap());
    let expected = std::fs::read_to_string(dir.join("expected.tsv")).unwrap();
    for line in expected.lines() {
        let mut fields = line.split('\t');
        let (name, result, values) = (
            fields.next().unwrap(),
            fields.next().unwrap(),
            fields.next().unwrap_or(""),
        );
        let f = std::fs::File::open(dir.join(name)).unwrap();
        let mut p = Probe::new(f.as_fd(), 0, 0).unwrap();
        if name.contains("4096") {
            p.set_sector_size(4096);
        }
        let get = |key: &str| {
            values
                .split(' ')
                .find_map(|v| v.strip_prefix(key)?.strip_prefix('='))
        };
        let id = |s: Option<&str>| s.and_then(|s| sd_id128_from_string(s).ok());
        let sb = p.superblock(None);
        assert_eq!(sb == Err(Errno::EUCLEAN), result == "ambiguous", "{name}");
        let sb = sb.unwrap_or(None);
        let usage = sb.map(|s| match s.usage {
            Usage::Filesystem => "filesystem",
            Usage::Crypto => "crypto",
            Usage::Other => "other",
        });
        assert_eq!(
            (sb.map(|s| s.kind), usage),
            (get("TYPE"), get("USAGE")),
            "{name}"
        );
        assert_eq!(sb.and_then(|s| s.uuid), id(get("UUID")), "{name}");
        let table = p.partition_table().unwrap();
        assert_eq!(table.as_ref().map(|t| t.kind), get("PTTYPE"), "{name}");
        assert_eq!(
            table.as_ref().and_then(|t| t.uuid),
            id(get("PTUUID")),
            "{name}"
        );
    }
}

/// Images come from anywhere. Upstream leaves them to libblkid.
#[test]
#[ignore = "takes long"]
fn fuzz_superblocks() {
    const LENGTH: usize = 0x12000;
    sd_basic::log::fuzz_setup_logging();
    let with = |pieces: &[(usize, &[u8])]| {
        let mut data = vec![0; LENGTH];
        for (at, piece) in pieces {
            data[*at..at + piece.len()].copy_from_slice(piece);
        }
        data
    };
    let mut mbr = [0; 66];
    mbr[4] = 0x83;
    mbr[9] = 1;
    mbr[13] = 8;
    mbr[64..].copy_from_slice(b"\x55\xaa");
    let mut gpt = b"EFI PART\0\0\x01\0\x5c\0\0\0".to_vec();
    gpt.extend([0; 8]);
    for lba in [1u64, 8191, 34, 8158, 0, 0, 2] {
        gpt.extend(lba.to_le_bytes());
    }
    gpt.extend([128, 0, 0, 0, 128, 0, 0, 0]);
    let seeds = [
        with(&[(0, SQUASHFS)]),
        with(&[(0x8001, b"CD001")]),
        with(&[(0x438, b"\x53\xef"), (0x44c, b"\x01"), (0x458, b"\0\x01")]),
        with(&[(0x10040, b"_BHRfS_M")]),
        with(&[(0, b"XFSB\0\0\x10\0")]),
        with(&[
            (
                0,
                b"\xeb\x3c\x90MSDOS5.0\0\x02\x04\x04\0\x02\0\x02\0\x40\xf8\x40\0",
            ),
            (54, b"FAT16   "),
            (510, b"\x55\xaa"),
        ]),
        with(&[(0, b"\xeb\x76\x90EXFAT   "), (510, b"\x55\xaa")]),
        with(&[(0x400, b"\x10\x20\xf5\xf2")]),
        with(&[(0x400, b"\xe2\xe1\xf5\xe0")]),
        with(&[(4086, b"SWAPSPACE2"), (1024, b"\x01\0\0\0\xff\x01")]),
        with(&[(0, b"LUKS\xba\xbe\0\x02")]),
        with(&[(0, b"verity\0\0\x01\0\0\0\x01\0\0\0")]),
        with(&[(446, &mbr)]),
        with(&[(446, &mbr), (512, &gpt), (1024, &[7; 128])]),
    ];
    fuzz_harness::Target::without_corpus("fuzz-superblocks")
        .seeds(seeds)
        .max_len(LENGTH)
        .run(|data| {
            let f = image(4 * MIB, &[(0, data)]);
            for sector_size in [512, 4096] {
                let mut probe = Probe::new(f.as_fd(), 0, 0).unwrap();
                probe.set_sector_size(sector_size);
                let _ = probe.superblock(None);
                let _ = probe.partition_table();
            }
        });
}
