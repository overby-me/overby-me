//! Damaged archives, see `fuzz-harness`.

use std::os::fd::AsFd;

use fuzz_harness::{MemFile, Target};
use sd_basic::log::fuzz_setup_logging;

use crate::{AclEntry, AclTag, AclType, ArchiveFormat, Entry, Reader};

/// The headers of tar have a checksum. Without the right one nothing behind it would ever be reached.
fn with_checksums(data: &[u8]) -> Vec<u8> {
    let mut data = data.to_vec();
    for block in data.as_chunks_mut::<512>().0 {
        if block[257..].starts_with(b"ustar") {
            block[148..156].fill(b' ');
            let sum: u32 = block.iter().map(|b| u32::from(*b)).sum();
            block[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        }
    }
    data
}

fn entry(name: &str, kind: u32) -> Entry {
    let mut e = Entry::new();
    e.pathname = Some(name.into());
    e.set_filetype(kind);
    e.set_perm(0o644);
    e
}

/// All that our own archives have in them, in the format for `filename`.
fn written(filename: &str) -> Vec<u8> {
    let file = MemFile::new(b"");
    let mut w = ArchiveFormat::new(Some(filename))
        .unwrap()
        .open(file.as_fd())
        .unwrap();
    let mut e = entry("./dir/file", libc::S_IFREG);
    e.set_size(5);
    e.uid = Some(1 << 22);
    e.mtime = Some((1_700_000_000, 5));
    e.add_xattr(b"user.a", b"\0value");
    for (tag, id) in [(AclTag::User, 77), (AclTag::Mask, -1)] {
        let permset = 4;
        assert!(e.add_acl(AclType::Access, AclEntry { tag, permset, id }));
    }
    w.write_header(&e).unwrap();
    w.write_data(b"hello").unwrap();
    let mut e = entry("./sparse", libc::S_IFREG);
    e.set_size(8192);
    e.add_sparse(4096, 512);
    let _ = w.write_header(&e);
    let _ = w.write_data(&[b'x'; 8192]);
    let mut e = entry(&"./long".repeat(40), libc::S_IFLNK);
    e.set_symlink("target".repeat(30).as_bytes());
    let _ = w.write_header(&e);
    let mut e = entry("./device", libc::S_IFCHR);
    e.rdev = Some((1, 3));
    let _ = w.write_header(&e);
    let mut e = entry("./link", libc::S_IFREG);
    e.set_hardlink(b"./dir/file");
    let _ = w.write_header(&e);
    w.finish().unwrap();
    drop(w);
    std::fs::read(file.path()).unwrap()
}

/// GNU tar: a long name, and the sparse file of its old format.
fn of_gnu() -> Vec<u8> {
    let header = |name: &str, kind: u8, size: usize| {
        let mut h = vec![0; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..107].copy_from_slice(b"0000644");
        h[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
        h[156] = kind;
        h[257..265].copy_from_slice(b"ustar  \0");
        h
    };
    let mut all = header("././@LongLink", b'L', 200);
    all.extend([b'n'; 200]);
    all.resize(1024, 0);
    let mut sparse = header("x", b'S', 512);
    sparse[386..410].copy_from_slice(b"00000001000\000000001000\0");
    sparse[483..494].copy_from_slice(b"00000100000");
    all.extend(sparse);
    all.extend([b'y'; 512]);
    all.extend([0; 1024]);
    with_checksums(&all)
}

/// The format of SVR4, and the older one of POSIX.
fn cpio(is_new: bool) -> Vec<u8> {
    let mut all = Vec::new();
    for (name, contents) in [("dir/file\0", "hello"), ("TRAILER!!!\0", "")] {
        let (n, m) = (name.len(), contents.len());
        let header = if is_new {
            let fields = [1, 0o100_644, 0, 0, 2, 0, m, 0, 0, 0, 0, n, 0];
            let fields = fields.map(|f| format!("{f:08x}"));
            format!("070701{}", fields.concat())
        } else {
            let fields = [0, 1, 0o100_644, 0, 0, 1, 0].map(|f| format!("{f:06o}"));
            format!("070707{}{:011o}{n:06o}{m:011o}", fields.concat(), 0)
        };
        for part in [&(header + name), contents] {
            all.extend(part.as_bytes());
            if is_new {
                all.resize(all.len().next_multiple_of(4), 0);
            }
        }
    }
    all
}

#[test]
#[ignore = "takes long"]
fn fuzz_archive() {
    fuzz_setup_logging();
    let seeds = [written("x.tar"), of_gnu(), cpio(true), cpio(false)];
    for seed in &seeds {
        let file = MemFile::new(seed);
        let mut r = Reader::new(file.as_fd()).unwrap();
        while let Some((_, warning)) = r.next_entry().unwrap() {
            assert_eq!(warning, None);
        }
    }
    Target::without_corpus("fuzz-archive")
        .seeds(seeds)
        .words([
            "GNU.sparse.major=1",
            "GNU.sparse.map=0,1,5,2",
            "SCHILY.xattr.user.b=",
            "SCHILY.acl.access=",
            "SCHILY.acl.ace=",
            "LIBARCHIVE.xattr.a=",
            "hdrcharset=BINARY",
            "path=",
            "size=",
            "070702",
        ])
        .run(|data| {
            let archive = MemFile::new(&with_checksums(data));
            let Ok(mut r) = Reader::new(archive.as_fd()) else {
                return;
            };
            while let Ok(Some((mut entry, _))) = r.next_entry() {
                let contents = MemFile::new(b"");
                let _ = r.read_data_into_fd(contents.as_fd());
                for kind in [AclType::Access, AclType::Default] {
                    let _ = entry.acl(kind);
                }
                // What can be read can be written, or is refused. The rest of the size becomes zeros.
                entry.set_size(entry.size().min(4096));
                for filename in ["x.tar", "x.zip"] {
                    let copy = MemFile::new(b"");
                    let mut w = ArchiveFormat::new(Some(filename))
                        .unwrap()
                        .open(copy.as_fd())
                        .unwrap();
                    if w.write_header(&entry).is_ok() {
                        let _ = w.write_data(b"some text");
                    }
                    let _ = w.finish();
                }
            }
        });
}
