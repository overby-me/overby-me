use std::io::{Read, Seek, Write as _};
use std::os::fd::{AsFd, FromRawFd};

use sd_basic::hexdecoct::hexmem;

use super::*;
use crate::Reader;

fn tmpfile() -> std::fs::File {
    // SAFETY: the name is a string.
    let fd = unsafe { libc::memfd_create(c"x".as_ptr(), 0) };
    // SAFETY: it is new.
    unsafe { std::fs::File::from_raw_fd(fd) }
}

fn file(name: &str, data: &[u8]) -> Entry {
    let mut e = Entry::new();
    e.pathname = Some(name.into());
    e.set_filetype(libc::S_IFREG);
    e.set_perm(0o644);
    e.set_size(data.len() as i64);
    e
}

fn finished(f: &mut std::fs::File) -> Vec<u8> {
    f.rewind().unwrap();
    let mut data = Vec::new();
    f.read_to_end(&mut data).unwrap();
    f.rewind().unwrap();
    data
}

#[test]
fn there_and_back() {
    for filename in [None, Some("x.tar")] {
        let mut out = tmpfile();
        let format = ArchiveFormat::new(filename).unwrap();
        let mut w = format.open(out.as_fd()).unwrap();
        let mut data = vec![0; 3000];
        data[1000..1005].copy_from_slice(b"hello");
        let mut e = file("sparse", &data);
        e.add_sparse(1000, 5);
        e.add_xattr(b"user.a", b"1\n2");
        e.fflags = (0x80, 0);
        e.mtime = Some((-3, 0));
        w.write_header(&e).unwrap();
        w.write_data(&data).unwrap();
        // Shorter than its header says
        let e = file("short", b"0123456789");
        w.write_header(&e).unwrap();
        w.write_data(b"0123").unwrap();
        // Of this nothing is read at all.
        let mut e = file("gone", &data);
        e.add_sparse(1000, 5);
        w.write_header(&e).unwrap();
        w.finish().unwrap();
        drop(w);

        let tar = finished(&mut out);
        assert!(tar.len() < 10240 && tar.ends_with(&[0; 1024]));
        let mut r = Reader::new(out.as_fd()).unwrap();
        let next = |r: &mut Reader| {
            let (e, warning) = r.next_entry().unwrap().unwrap();
            assert_eq!(warning, None);
            let mut f = tmpfile();
            r.read_data_into_fd(f.as_fd()).unwrap();
            let position = f.stream_position().unwrap();
            f.set_len(position).unwrap();
            (e, finished(&mut f))
        };
        let (e, contents) = next(&mut r);
        assert_eq!(e.pathname.as_deref(), Some(&b"sparse"[..]));
        assert_eq!((e.fflags, e.mtime), ((0x80, 0), Some((-3, 0))));
        // Once as libarchive's attribute, once as star's
        assert!(e.xattrs().eq([(&b"user.a"[..], &b"1\n2"[..]); 2]));
        assert_eq!(contents, data);
        assert_eq!(next(&mut r).1, b"0123\0\0\0\0\0\0");
        assert_eq!(next(&mut r).1, [0; 3000]);
        assert!(r.next_entry().unwrap().is_none());
    }
}

/// The same bytes as those of libarchive
#[test]
fn seven_zip() {
    let archive = |entries: &[(&str, u32, Option<i64>, &str)]| {
        let mut out = tmpfile();
        let format = ArchiveFormat::new(Some("x.7z")).unwrap();
        let mut w = format.open(out.as_fd()).unwrap();
        w.charset = Charset::Utf8;
        for (name, mode, mtime, contents) in entries {
            let mut e = file(name, contents.as_bytes());
            (e.mode, e.mtime) = (*mode, mtime.map(|t| (t, 500)));
            if e.filetype() == libc::S_IFLNK {
                e.set_symlink(contents.as_bytes());
            }
            w.write_header(&e).unwrap();
            if e.filetype() == libc::S_IFREG {
                w.write_data(contents.as_bytes()).unwrap();
            }
        }
        w.finish().unwrap();
        drop(w);
        hexmem(&finished(&mut out))
    };
    let nothing = "377abcaf271c00038d9bd50f0000000000000000000000000000000000000000";
    assert_eq!(archive(&[]), nothing);
    // The header is not compressed.
    let one = "377abcaf271c0003c02a8ecc0f000000000000004800000000000000cc254d7700341949ee8e6821ffffffb9e00000010406\
         0001090f00070b01000123030101055d000080000c0500080a0186a6103600000501110b00660069006c0065000000140a01\
         008516d7d5deb19d01150601002080a4810000";
    assert_eq!(archive(&[("file", 0o100_644, Some(1), "hello")]), one);
    let all = "377abcaf271c0003e38da9d7a9000000000000002200000000000000b5b727c800341949ee8e0e6087db0e77fffff649c000\
         0000813307ae0fcf16310c07c8438083815bffac76cf783f0e62900b92a7b9ae028d3c145560cf6e3eace526e319f8558781\
         9fc2ea33762a4452455b884ca67cc8fa9481f05403f2ddb9f01798d35ca733597a1c0eb9e0602b0cad3eae6ce94167717a7d\
         e3e37384d382ba063da64b14da8bd90fce08858822d4f98e70214a6faf38f645527e7687ec1df59e641e3c4b597fff16e440\
         001706120109809700070b01000123030101055d000080000c80bb0a01aebcc46a0000";
    let entries = [
        (".", 0o40755, Some(1_700_000_000), ""),
        ("./b", 0o40555, Some(-1), ""),
        ("./\u{e9}", 0o100_600, None, "hello"),
        ("./empty", 0o100_400, Some(3), ""),
        ("./link", 0o120_777, Some(4), "b/c"),
        ("./c", 0o40755, Some(5), ""),
    ];
    assert_eq!(archive(&entries), all);
    // A directory that is there already is left out, a file is not.
    let twice = [
        entries[0], entries[1], entries[1], entries[2], entries[3], entries[4], entries[5],
    ];
    assert_eq!(archive(&twice), all);
    let twice = [
        entries[0], entries[3], entries[1], entries[2], entries[3], entries[4], entries[5],
    ];
    assert_ne!(archive(&twice), all);
}

/// Contents that are missing become zeros, and more than the size is left out.
#[test]
fn seven_zip_sizes() {
    let archive = |parts: &[&[u8]]| {
        let mut out = tmpfile();
        let format = ArchiveFormat::new(Some("x.7z")).unwrap();
        let mut w = format.open(out.as_fd()).unwrap();
        w.write_header(&file("a", &[0; 5000])).unwrap();
        parts.iter().for_each(|p| w.write_data(p).unwrap());
        w.write_header(&file("b", b"b")).unwrap();
        w.write_data(b"b").unwrap();
        w.finish().unwrap();
        drop(w);
        finished(&mut out)
    };
    let expected = archive(&[&[1; 1000], &[0; 4000]]);
    assert_eq!(archive(&[&[1; 1000]]), expected);
    assert_eq!(archive(&[&[1; 1000], &[0; 3000], &[0; 9000]]), expected);
    assert_ne!(archive(&[&[1; 1000], &[0; 3000], &[2; 9000]]), expected);
}

/// Pipes get whole blocks, as tapes did.
#[test]
fn padding_of_pipes() {
    let (mut from, to) = std::io::pipe().unwrap();
    let mut w = ArchiveFormat::new(None).unwrap().open(to.as_fd()).unwrap();
    w.write_header(&file("x", b"")).unwrap();
    drop(w);
    drop(to);
    let mut data = Vec::new();
    from.read_to_end(&mut data).unwrap();
    assert_eq!(data.len(), 10240);
}

#[test]
fn what_formats_refuse() {
    let error = |filename: &str, e: &Entry| {
        let out = tmpfile();
        let format = ArchiveFormat::new(Some(filename))?;
        format.open(out.as_fd())?.write_header(e)
    };
    let refused = |filename: &str, e: &Entry| error(filename, e).unwrap_err().to_string();
    let mut dir = file("d", b"");
    dir.set_filetype(libc::S_IFDIR);
    dir.size = None;
    assert_eq!(refused("x.cpio", &dir), "Size required");
    let regular = "Regular file required for non-pseudo member";
    assert_eq!(refused("x.a", &dir), regular);
    assert_eq!(error("x.zip", &dir), Ok(()));
    let mut fifo = file("f", b"");
    fifo.set_filetype(libc::S_IFIFO);
    let zip = "f: zip format cannot archive named pipes";
    assert_eq!(refused("x.zip", &fifo), zip);
    assert_eq!(error("x.tar", &fifo), Ok(()));
    fifo.set_filetype(libc::S_IFSOCK);
    let pax = "f: pax format cannot archive sockets";
    assert_eq!(refused("x.tar", &fifo), pax);
    assert_eq!(refused("x.tar.foo", &dir), "No such format 'x.tar.foo'");
    let mut large = file("large", b"");
    large.set_size(1 << 32);
    let too_large = "Ignore over 4294967296 bytes file. This file too large";
    assert_eq!(refused("x.iso", &large), too_large);
    large.set_size((1 << 32) - 1);
    assert_eq!(error("x.iso", &fifo), Ok(()));
}

#[test]
fn errors_of_the_descriptor() {
    let mut full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    full.flush().unwrap();
    let mut w = ArchiveFormat::new(None)
        .unwrap()
        .open(full.as_fd())
        .unwrap();
    w.write_header(&file("x", b"")).unwrap();
    assert_eq!(w.finish(), Err("Write error".into()));
}
