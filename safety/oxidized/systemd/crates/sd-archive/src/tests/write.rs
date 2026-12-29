use std::io::{Read, Seek, Write as _};
use std::os::fd::{AsFd, FromRawFd};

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
