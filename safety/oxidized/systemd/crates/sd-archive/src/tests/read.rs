use std::os::fd::{AsFd, FromRawFd, OwnedFd};

use super::*;
use crate::limits;

/// What is repeated so often after something else.
struct Repeat {
    start: Vec<u8>,
    then: Vec<u8>,
    times: usize,
    at: usize,
}

fn repeat(start: Vec<u8>, then: Vec<u8>, times: usize) -> Repeat {
    Repeat {
        start,
        then,
        times,
        at: 0,
    }
}

impl Source for Repeat {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.at == self.start.len() && self.times > 0 {
            self.start.clone_from(&self.then);
            self.times -= 1;
            self.at = 0;
        }
        let rest = &self.start[self.at..];
        let n = rest.len().min(buffer.len());
        buffer[..n].copy_from_slice(&rest[..n]);
        self.at += n;
        Ok(n)
    }

    fn skip(&mut self, _n: u64) -> std::io::Result<u64> {
        Ok(0)
    }
}

fn header(name: &str, kind: u8, size: usize, magic: &[u8; 8]) -> Vec<u8> {
    let mut h = vec![0; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    h[100..108].copy_from_slice(b"0000644\0");
    h[124..136].copy_from_slice(format!("{size:011o} ").as_bytes());
    h[156] = kind;
    h[257..265].copy_from_slice(magic);
    sum(&mut h);
    h
}

fn sum(h: &mut [u8]) {
    h[148..156].fill(b' ');
    let n: u32 = h[..512].iter().map(|b| u32::from(*b)).sum();
    h[148..155].copy_from_slice(format!("{n:06o}\0").as_bytes());
}

const USTAR: &[u8; 8] = b"ustar\x0000";
const GNU: &[u8; 8] = b"ustar  \0";

fn error_of(source: Repeat) -> String {
    let mut r = Reader::from_source(Box::new(source)).unwrap();
    r.next_entry().unwrap_err().to_string()
}

/// GNU tar's old format goes on with blocks of 21 parts until one says that it is the last.
#[test]
fn endless_sparse_map() {
    let mut start = header("x", b'S', 0, GNU);
    start[386] = b'0';
    start[482] = 1;
    sum(&mut start);
    let part = format!("{:011o}\0{:011o}\0", 1, 1);
    let mut then = part.repeat(21).into_bytes();
    then.extend([1, 0, 0, 0, 0, 0, 0, 0]);
    let times = limits::SPARSE_BLOCKS / 21 + 10;
    let error = error_of(repeat(start, then, times));
    assert_eq!(error, "Too many parts in sparse file");
}

#[test]
fn endless_attributes() {
    let value = "x".repeat(15 << 20);
    let record = |n: usize| format!("{n} SCHILY.xattr.user.a={value}\n");
    let then = record(record(10_000_000).len()).into_bytes();
    let times = 6;
    let mut start = header("x", b'x', then.len() * times, USTAR);
    start.truncate(512);
    let error = error_of(repeat(start, then, times + 1));
    assert_eq!(error, "Extended attributes too large");
}

/// Hardly anything has to be there for each of these.
#[test]
fn endless_tiny_attributes() {
    let record = b"23 LIBARCHIVE.xattr.a=\n".to_vec();
    let times = limits::XATTRS / limits::ITEM;
    let start = header("x", b'x', record.len() * times, USTAR);
    let error = error_of(repeat(start, record, times));
    assert_eq!(error, "Extended attributes too large");
}

/// Headers of files that have one more link, without a name. Each file is another one.
struct TinyLinks(u32);

impl Source for TinyLinks {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let mut n = 0;
        for entry in buffer.as_chunks_mut::<112>().0 {
            entry.fill(b'0');
            entry[..6].copy_from_slice(b"070701");
            entry[6..14].copy_from_slice(format!("{:08x}", self.0).as_bytes());
            entry[14..22].copy_from_slice(b"000081a4");
            entry[38..46].copy_from_slice(b"00000002");
            entry[94..102].copy_from_slice(b"00000001");
            entry[110..].fill(0);
            self.0 += 1;
            n += entry.len();
        }
        Ok(n)
    }

    fn skip(&mut self, _n: u64) -> std::io::Result<u64> {
        Ok(0)
    }
}

#[test]
fn endless_tiny_links() {
    let mut r = Reader::from_source(Box::new(TinyLinks(0))).unwrap();
    let mut n = 0;
    let error = loop {
        match r.next_entry() {
            Ok(Some((e, _))) => {
                assert_eq!(e.pathname.as_deref(), Some(&b""[..]));
                n += 1;
            }
            r => break r.unwrap_err().to_string(),
        }
    };
    assert_eq!(error, "Out of memory adding file to list");
    assert_eq!(n, limits::CPIO_LINKS / limits::ITEM);
}

/// gzip that contains itself, `test_read_filter_gzip_recursive.gz` of libarchive. Decompressing is the business of others.
#[test]
fn nothing_is_decompressed() {
    let error = |data: &[u8]| {
        let r = Reader::from_source(Box::new(repeat(data.to_vec(), Vec::new(), 0)));
        r.err().unwrap().to_string()
    };
    let data = include_bytes!("recursive.gz");
    assert_eq!(error(data), "Unrecognized archive format");
}

#[test]
fn endless_links() {
    // Files of which there is always one more link
    let mut l = Vec::new();
    for i in 0..20 {
        let fields = [i, 0o100644, 0, 0, 2, 0, 0, 0, 0, 0, 0, 1 << 20, 0];
        l.extend(b"070701");
        l.extend(fields.iter().flat_map(|f| format!("{f:08x}").into_bytes()));
        l.resize(l.len() + (1 << 20) - 1, b'n');
        l.extend([0; 3]);
    }
    let source = repeat(l, Vec::new(), 0);
    let mut r = Reader::from_source(Box::new(source)).unwrap();
    let mut n = 0;
    let error = loop {
        match r.next_entry() {
            Ok(Some(_)) => n += 1,
            r => break r.unwrap_err().to_string(),
        }
    };
    assert_eq!(error, "Out of memory adding file to list");
    assert_eq!(n, 15);
}

/// Contents that go beyond what the entry says never get into the file.
#[test]
fn declared_size() {
    let pax = "22 GNU.sparse.major=1\n22 GNU.sparse.minor=0\n24 GNU.sparse.realsize=5\n";
    let mut tar = header("x", b'x', pax.len(), USTAR);
    tar.extend(pax.bytes());
    tar.resize(1024, 0);
    tar.extend(header("x", b'0', 1024, USTAR));
    tar.extend(b"1\n0\n5\n");
    tar.resize(2048, 0);
    tar.extend([b'y'; 512]);
    let source = repeat(tar, Vec::new(), 0);
    let mut r = Reader::from_source(Box::new(source)).unwrap();
    // All of the file is one part.
    let error = r.next_entry().unwrap_err().to_string();
    assert_eq!(error, "Malformed sparse map data");

    let mut tar = header("x", b'1', 512, b"ustar\x0099");
    tar.extend([b'y'; 512]);
    let source = repeat(tar, Vec::new(), 0);
    let mut r = Reader::from_source(Box::new(source)).unwrap();
    let (e, warning) = r.next_entry().unwrap().unwrap();
    assert!(e.is_hardlink() && warning.is_none());
    // SAFETY: the name is a string.
    let fd = unsafe { libc::memfd_create(c"x".as_ptr(), 0) };
    // SAFETY: it is new.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    r.read_data_into_fd(fd.as_fd()).unwrap();
    assert_eq!(seek(fd.as_fd(), 0), Some(512));
    assert!(r.next_entry().unwrap().is_none());
}

#[test]
fn no_archive() {
    for data in [&b""[..], b"x", &[b'x'; 2000]] {
        let source = repeat(data.to_vec(), Vec::new(), 0);
        let r = Reader::from_source(Box::new(source));
        assert_eq!(r.err().unwrap().to_string(), "Unrecognized archive format");
    }
}
