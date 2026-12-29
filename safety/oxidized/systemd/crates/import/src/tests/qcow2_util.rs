use std::os::fd::AsFd;

use sd_basic::memfd_util::{memfd_new, memfd_new_and_seal};

use super::*;
use fuzz_harness::{MemFile, Target};

const CLUSTER: usize = 512;

/// The images of upstream's corpus for fuzz-qcow2: 8 clusters, of which the first is `data`.
fn image(version: u32, entry: u64, data: &[u8]) -> Vec<u8> {
    let mut b = vec![0; 4 * CLUSTER];
    let mut put = |offset: usize, v: &[u8]| b[offset..offset + v.len()].copy_from_slice(v);
    put(0, &QCOW2_MAGIC.to_be_bytes());
    put(4, &version.to_be_bytes());
    put(20, &9u32.to_be_bytes());
    put(24, &(8 * CLUSTER as u64).to_be_bytes());
    put(36, &1u32.to_be_bytes());
    put(40, &(CLUSTER as u64).to_be_bytes());
    put(100, &104u32.to_be_bytes());
    put(CLUSTER, &(QCOW2_COPIED | 2 * CLUSTER as u64).to_be_bytes());
    put(2 * CLUSTER, &entry.to_be_bytes());
    put(3 * CLUSTER, data);
    b
}

fn plain() -> Vec<u8> {
    image(2, QCOW2_COPIED | 3 * CLUSTER as u64, b"HELLO QCOW2 DATA")
}

fn compressed() -> Vec<u8> {
    let data = [0x63, 0x60, 0x18, 0x05, 0x23, 0x19, 0, 0];
    image(2, QCOW2_COMPRESSED | 3 * CLUSTER as u64, &data)
}

fn convert(b: &[u8]) -> Result<Vec<u8>> {
    let qcow2 = memfd_new_and_seal(Some("qcow2-in"), b)?;
    let raw = memfd_new(Some("qcow2-out"))?;
    sd_basic::io_util::loop_write(raw.as_fd(), [0xff; 3])?;
    qcow2_convert(qcow2.as_fd(), raw.as_fd())?;
    let mut out = vec![0; fstat_size(raw.as_fd())];
    pread_exact(raw.as_fd(), &mut out, 0)?;
    Ok(out)
}

fn fstat_size(fd: BorrowedFd) -> usize {
    nix::sys::stat::fstat(fd).unwrap().st_size as usize
}

#[test]
fn plain_cluster() {
    for version in [2, 3] {
        let mut b = plain();
        b[7] = version;
        let out = convert(&b).unwrap();
        assert_eq!(out.len(), 8 * CLUSTER);
        assert_eq!(&out[..16], b"HELLO QCOW2 DATA");
        assert!(out[16..].iter().all(|b| *b == 0));
    }
}

#[test]
fn compressed_cluster() {
    // One cluster of zeroes. With other parameters there is not exactly one.
    assert_eq!(convert(&compressed()), Ok(vec![0; 8 * CLUSTER]));
    let mut b = compressed();
    b[3 * CLUSTER] = 0xff;
    assert_eq!(convert(&b), Err(Errno::EBADMSG));
}

#[test]
fn detect() {
    for (b, expected) in [
        (plain(), Ok(true)),
        (b"QFI\xfa".to_vec(), Ok(false)),
        (b"QFI".to_vec(), Err(Errno::EIO)),
    ] {
        let fd = memfd_new_and_seal(Some("qcow2-in"), &b).unwrap();
        assert_eq!(qcow2_detect(fd.as_fd()), expected);
    }
}

#[test]
fn bad_headers() {
    assert_eq!(convert(&plain()[..103]), Err(Errno::EIO));
    for (offset, value, expected) in [
        (3, 0xfa, Errno::EBADMSG),
        (7, 1, Errno::EOPNOTSUPP),
        (7, 4, Errno::EOPNOTSUPP),
        (35, 1, Errno::EOPNOTSUPP),
        (23, 8, Errno::EBADMSG),
        (23, 22, Errno::EBADMSG),
        (31, 1, Errno::EBADMSG),
        (36, 3, Errno::EBADMSG),
        // The table is longer than the file.
        (37, 1, Errno::EIO),
        // A compressed second level.
        (512, 0x40, Errno::EOPNOTSUPP),
        // Data behind the end of the file.
        (1024, 0x01, Errno::EINVAL),
    ] {
        let mut b = plain();
        b[offset] = value;
        let r = convert(&b);
        assert!(
            r == Err(expected) || offset == 1024 && r == Err(Errno::EIO),
            "{offset}: {r:?}"
        );
    }

    for (offset, value, expected) in [(79, 1, Errno::EOPNOTSUPP), (103, 103, Errno::EBADMSG)] {
        let mut b = plain();
        b[7] = 3;
        b[offset] = value;
        assert_eq!(convert(&b), Err(expected), "{offset}");
        // Version 2 does not have these fields.
        b[7] = 2;
        assert!(convert(&b).is_ok(), "{offset}");
    }
}

/// Upstream's fuzz-qcow2.c.
#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_qcow2() {
    sd_basic::log::fuzz_setup_logging();
    Target::new("fuzz-qcow2")
        .seeds([plain(), compressed()])
        // The largest table that upstream allows has 256 MiB.
        .memory(300 << 20)
        .run(|data| {
            let qcow2 = MemFile::new(data);
            if qcow2_detect(qcow2.as_fd()) == Ok(true) {
                let _ = qcow2_convert(qcow2.as_fd(), MemFile::new(&[]).as_fd());
            }
        });
}

/// What fuzz-qcow2 looks for: whatever is in the file, it may only fail.
#[test]
fn mutations() {
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed as usize
    };
    for _ in 0..3000 {
        let mut b = if next() % 2 == 0 {
            plain()
        } else {
            compressed()
        };
        for _ in 0..=next() % 4 {
            let start = [0, 20, 32, CLUSTER, 2 * CLUSTER][next() % 5];
            b[start + next() % 24] = next() as u8;
        }
        // Sparse, but still too large for a memfd that is read back.
        if u64::from_be_bytes(b[24..32].try_into().unwrap()) < 1 << 24 {
            let _ = convert(&b);
        }
    }
}
