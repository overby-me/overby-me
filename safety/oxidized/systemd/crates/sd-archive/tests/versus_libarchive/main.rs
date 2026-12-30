//! Archives for libarchive and for our reader, and entries for its writers and ours: the same has to come out, down to the texts of
//! errors and warnings.
//!
//! `$LIBARCHIVE` is the path of libarchive.so.13, `$LIBARCHIVE_TESTS` the directory `libarchive/test` of its sources, whose archives
//! are read as they are and damaged. `$ARCHIVE_CORPUS` is a directory with more archives, and `$N` the number of random cases.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::time::{SystemTime, UNIX_EPOCH};

use sd_archive::{AclEntry, AclTag, AclType, ArchiveFormat, Entry, Reader};

mod library;
mod random;

use library::library;
use random::Random;

type Acl = Vec<(i32, i32, i32)>;

/// What was read, one after the other.
#[derive(PartialEq)]
enum Dump {
    Error(String),
    Entry {
        warning: Option<String>,
        pathname: Option<Vec<u8>>,
        is_hardlink: bool,
        hardlink: Option<Vec<u8>>,
        symlink: Option<Vec<u8>>,
        mode: u32,
        mtime: Option<(i64, u32)>,
        uid: Option<i64>,
        gid: Option<i64>,
        rdev: (u32, u32),
        fflags: (u32, u32),
        xattrs: Vec<(Vec<u8>, Vec<u8>)>,
        /// Access and default.
        acls: [Option<Acl>; 2],
    },
    /// Parts with data, and where the descriptor was left.
    Contents(Vec<(u64, Vec<u8>)>, u64, Option<String>),
}

impl Dump {
    fn has_contents(&self) -> bool {
        matches!(self, Self::Entry { mode, is_hardlink: false, .. } if mode & libc::S_IFMT == libc::S_IFREG)
    }

    /// The file can be too large to look at all of it.
    fn contents(out: OwnedFd, error: Option<String>) -> Self {
        let mut f = File::from(out);
        let position = f.stream_position().unwrap();
        let mut parts = Vec::new();
        let mut at = 0;
        loop {
            // SAFETY: only the offset changes.
            let start = unsafe { libc::lseek(f.as_raw_fd(), at, libc::SEEK_DATA) };
            if start < 0 {
                return Self::Contents(parts, position, error);
            }
            // SAFETY: as above.
            let end = unsafe { libc::lseek(f.as_raw_fd(), start, libc::SEEK_HOLE) };
            f.seek(SeekFrom::Start(start as u64)).unwrap();
            let mut data = vec![0; (end - start) as usize];
            f.read_exact(&mut data).unwrap();
            parts.push((start as u64, data));
            at = end;
        }
    }
}

struct Bytes<'a>(&'a [u8]);

impl fmt::Debug for Bytes<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let n = self.0.len().min(100);
        write!(
            f,
            "{:?} ({})",
            String::from_utf8_lossy(&self.0[..n]),
            self.0.len()
        )
    }
}

impl fmt::Debug for Dump {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Error(e) => write!(f, "error: {e}"),
            Self::Contents(parts, position, error) => {
                write!(f, "contents until {position}, error {error:?}:")?;
                parts
                    .iter()
                    .try_for_each(|(o, d)| write!(f, " {o}: {:?}", Bytes(d)))
            }
            Self::Entry {
                warning,
                pathname,
                is_hardlink,
                hardlink,
                symlink,
                mode,
                mtime,
                uid,
                gid,
                rdev,
                fflags,
                xattrs,
                acls,
            } => {
                let names = [pathname, hardlink, symlink].map(|n| n.as_deref().map(Bytes));
                write!(
                    f,
                    "{names:?} link {is_hardlink} mode {mode:o} mtime {mtime:?} owner {uid:?} {gid:?} rdev {rdev:?} "
                )?;
                write!(f, "fflags {fflags:x?} ACLs {acls:?} warning {warning:?}")?;
                xattrs
                    .iter()
                    .try_for_each(|(n, v)| write!(f, " {:?} {:?}", Bytes(n), Bytes(v)))
            }
        }
    }
}

/// An entry to be written.
#[derive(Clone, Default)]
struct New {
    pathname: Vec<u8>,
    hardlink: Option<Vec<u8>>,
    symlink: Option<Vec<u8>>,
    mode: u32,
    uid: u32,
    gid: u32,
    size: Option<i64>,
    mtime: (i64, u32),
    ctime: (i64, u32),
    rdev: Option<(u32, u32)>,
    fflags: u32,
    xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    /// Whether it belongs to the default ACL, tag, permissions and ID.
    acl: Vec<(bool, i32, u8, u32)>,
    sparse: Vec<(i64, i64)>,
    data: Vec<u8>,
}

impl fmt::Debug for New {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let names = [
            Some(&self.pathname),
            self.hardlink.as_ref(),
            self.symlink.as_ref(),
        ];
        write!(
            f,
            "{:?} mode {:o} ",
            names.map(|n| n.map(|n| Bytes(n))),
            self.mode
        )?;
        write!(
            f,
            "owner {} {} size {:?} mtime {:?} ",
            self.uid, self.gid, self.size, self.mtime
        )?;
        write!(
            f,
            "ctime {:?} rdev {:?} fflags {:x} ",
            self.ctime, self.rdev, self.fflags
        )?;
        write!(f, "xattrs {:?} ACL {:?} ", self.xattrs, self.acl)?;
        write!(f, "sparse {:?} data {}", self.sparse, self.data.len())
    }
}

/// libarchive's numbers for them.
const TAGS: [(i32, AclTag); 6] = [
    (10001, AclTag::User),
    (10002, AclTag::UserObj),
    (10003, AclTag::Group),
    (10004, AclTag::GroupObj),
    (10005, AclTag::Mask),
    (10006, AclTag::Other),
];

fn memfd() -> OwnedFd {
    // SAFETY: the name is a string.
    let fd = unsafe { libc::memfd_create(c"archive".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0);
    // SAFETY: it is new, and nobody else has it.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

fn memfd_with(data: &[u8]) -> OwnedFd {
    let mut f = File::from(memfd());
    f.write_all(data).unwrap();
    f.rewind().unwrap();
    f.into()
}

/// All of a file.
fn rewind(fd: OwnedFd) -> Vec<u8> {
    let mut f = File::from(fd);
    f.rewind().unwrap();
    let mut data = Vec::new();
    f.read_to_end(&mut data).unwrap();
    data
}

fn read(file: &OwnedFd) -> Vec<Dump> {
    let mut l = Vec::new();
    let mut reader = match Reader::new(file.as_fd()) {
        Ok(r) => r,
        Err(e) => return vec![Dump::Error(e.to_string())],
    };
    loop {
        let (e, warning) = match reader.next_entry() {
            Ok(Some(e)) => e,
            Ok(None) => return l,
            Err(e) => {
                l.push(Dump::Error(e.to_string()));
                return l;
            }
        };
        let acl = |type_| {
            let entries = e.acl(type_)?;
            let number = |tag| TAGS.iter().find(|t| t.1 == tag).unwrap().0;
            let entry = |a: &AclEntry| (number(a.tag), i32::from(a.permset), a.id);
            Some(entries.iter().map(entry).collect())
        };
        l.push(Dump::Entry {
            warning,
            pathname: e.pathname.clone(),
            is_hardlink: e.is_hardlink(),
            hardlink: e.hardlink().map(<[u8]>::to_vec),
            symlink: e.symlink().map(<[u8]>::to_vec),
            mode: e.mode,
            mtime: e.mtime,
            uid: e.uid,
            gid: e.gid,
            rdev: e.rdev.unwrap_or_default(),
            fflags: e.fflags,
            xattrs: e.xattrs().map(|(n, v)| (n.to_vec(), v.to_vec())).collect(),
            acls: [acl(AclType::Access), acl(AclType::Default)],
        });
        if l.last().is_some_and(Dump::has_contents) {
            let out = memfd();
            let error = reader.read_data_into_fd(out.as_fd()).err();
            let failed = error.is_some();
            l.push(Dump::contents(out, error.map(|e| e.to_string())));
            if failed {
                return l;
            }
        }
    }
}

fn write(format: Option<&str>, entries: &[New]) -> (Vec<u8>, Option<String>) {
    let out = memfd();
    let r = ArchiveFormat::new(format).and_then(|f| {
        let mut w = f.open(out.as_fd())?;
        for new in entries {
            let mut e = Entry::new();
            e.pathname = Some(new.pathname.clone());
            if let Some(target) = &new.hardlink {
                e.set_hardlink(target);
            } else {
                e.set_filetype(new.mode);
                e.uid = Some(new.uid.into());
                e.gid = Some(new.gid.into());
                if let Some(size) = new.size {
                    e.set_size(size);
                }
                e.rdev = new.rdev;
                e.mtime = Some(new.mtime);
                e.ctime = Some(new.ctime);
                match &new.symlink {
                    Some(target) => e.set_symlink(target),
                    None => e.set_perm(new.mode),
                }
                for (is_default, tag, permset, id) in &new.acl {
                    let type_ = if *is_default {
                        AclType::Default
                    } else {
                        AclType::Access
                    };
                    let tag = TAGS.iter().find(|t| t.0 == *tag).unwrap().1;
                    let entry = AclEntry {
                        tag,
                        permset: *permset,
                        id: *id as i32,
                    };
                    assert!(e.add_acl(type_, entry));
                }
                new.xattrs.iter().for_each(|(n, v)| e.add_xattr(n, v));
                new.sparse.iter().for_each(|(o, l)| e.add_sparse(*o, *l));
                e.fflags = (new.fflags, 0);
            }
            w.write_header(&e)?;
            new.data.chunks(65536).try_for_each(|d| w.write_data(d))?;
        }
        w.finish()
    });
    (rewind(out), r.err().map(|e| e.to_string()))
}

/// Upstream's tests have their archives as text.
fn uudecode(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let lines = text.split(|c| *c == b'\n');
    for line in lines.skip_while(|l| !l.starts_with(b"begin ")).skip(1) {
        if line.starts_with(b"end") {
            break;
        }
        let v: Vec<u8> = line.iter().map(|c| c.wrapping_sub(b' ') & 0x3F).collect();
        let Some((n, v)) = v.split_first() else {
            continue;
        };
        let mut bytes: Vec<u8> = Vec::new();
        for g in v.chunks_exact(4) {
            bytes.extend([
                g[0] << 2 | g[1] >> 4,
                g[1] << 4 | g[2] >> 2,
                g[2] << 6 | g[3],
            ]);
        }
        bytes.truncate((*n).into());
        out.extend(bytes);
    }
    out
}

fn files(dir: &str) -> Vec<(String, Vec<u8>)> {
    let mut l: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), p))
        .collect();
    l.sort();
    l.into_iter()
        .map(|(n, p)| (n, std::fs::read(p).unwrap()))
        .collect()
}

/// Name and contents of archives that are there already, without compression.
fn corpus() -> Vec<(String, Vec<u8>)> {
    let mut l = Vec::new();
    if let Ok(dir) = std::env::var("LIBARCHIVE_TESTS") {
        let is_text = |f: &(String, Vec<u8>)| f.0.ends_with(".uu");
        l.extend(
            files(&dir)
                .into_iter()
                .filter(is_text)
                .map(|(n, d)| (n, uudecode(&d))),
        );
        assert!(!l.is_empty());
    }
    if let Ok(dir) = std::env::var("ARCHIVE_CORPUS") {
        l.extend(files(&dir));
    }
    l.into_iter()
        .map(|(n, d)| {
            let plain = library().plain(&memfd_with(&d));
            (n, plain.unwrap_or(d))
        })
        .collect()
}

fn count() -> usize {
    std::env::var("N").map_or(20_000, |n| n.parse().unwrap())
}

/// Returns whether there was something to read.
fn compare(name: &str, data: &[u8]) -> bool {
    let theirs = library().read(&memfd_with(data));
    let ours = read(&memfd_with(data));
    if theirs != ours {
        let kept = std::env::temp_dir().join("differs.archive");
        std::fs::write(&kept, data).unwrap();
        let i = theirs.iter().zip(&ours).take_while(|(a, b)| a == b).count();
        panic!(
            "{name} differs at {i}, see {}\nlibarchive: {:#?}\nours: {:#?}",
            kept.display(),
            theirs.get(i),
            ours.get(i)
        );
    }
    theirs.iter().any(|d| matches!(d, Dump::Entry { .. }))
}

fn set_locale(name: &std::ffi::CStr) {
    // SAFETY: a string, and the tests of this program that care for it run one after the other.
    assert!(!unsafe { libc::setlocale(libc::LC_ALL, name.as_ptr()) }.is_null());
}

static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Once with UTF-8, once without.
fn in_locales(f: impl Fn(&str)) {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    for (name, locale) in [("C.UTF-8", c"C.UTF-8"), ("C", c"C")] {
        set_locale(locale);
        f(name);
    }
}

#[test]
#[ignore = "wants $LIBARCHIVE and an archive or two"]
fn archives_as_they_are() {
    let corpus = corpus();
    in_locales(|locale| {
        let with_entries = corpus.iter().filter(|(n, d)| compare(n, d)).count();
        println!(
            "{locale}: {} files, {with_entries} of them archives of ours",
            corpus.len()
        );
        assert!(with_entries > 0);
    });
}

#[test]
#[ignore = "wants $LIBARCHIVE and an archive or two"]
fn damaged_archives() {
    let corpus = corpus();
    let corpus: Vec<_> = corpus
        .into_iter()
        .filter(|(_, d)| !library().read(&memfd_with(d)).is_empty() && d.len() < 4 << 20)
        .collect();
    in_locales(|locale| {
        let mut r = Random::new(1);
        let mut with_entries = 0;
        for i in 0..count() {
            let (name, data) = &corpus[r.below(corpus.len())];
            let data = r.damage(data);
            with_entries += usize::from(compare(&format!("{name}, damage {i}"), &data));
        }
        println!(
            "{locale}: {} damaged archives, {with_entries} with entries",
            count()
        );
    });
}

#[test]
#[ignore = "wants $LIBARCHIVE"]
fn random_archives() {
    in_locales(|locale| {
        let mut r = Random::new(2);
        let mut with_entries = 0;
        for i in 0..count() {
            let data = if r.below(5) == 0 { r.cpio() } else { r.tar() };
            with_entries += usize::from(compare(&format!("random archive {i}"), &data));
        }
        println!(
            "{locale}: {} random archives, {with_entries} with entries",
            count()
        );
    });
}

type Written = (Vec<u8>, Option<String>);

/// An image by libarchive in a process of its own, as it crashes for some. `None` then.
fn image_of_library(entries: &[New]) -> Option<Written> {
    let (out, error) = (memfd(), memfd());
    // SAFETY: the other thread of this program only waits, and the new process ends without returning.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0);
    if pid == 0 {
        let (data, e) = library().write(Some("x.iso"), entries);
        File::from(out).write_all(&data).unwrap();
        if let Some(e) = e {
            File::from(error).write_all(e.as_bytes()).unwrap();
        }
        // SAFETY: this always works.
        unsafe { libc::_exit(0) };
    }
    let mut status = 0;
    // SAFETY: it is our child, and nobody else waits for it.
    assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
    if libc::WIFSIGNALED(status) {
        return None;
    }
    let error = String::from_utf8(rewind(error)).unwrap();
    Some((rewind(out), (!error.is_empty()).then_some(error)))
}

fn is_long_link(e: &New) -> bool {
    // Each component has two bytes more. The name is in the same record.
    let name = e.pathname.rsplit(|c| *c == b'/').next().unwrap();
    let size = |s: &Vec<u8>| s.len() + s.iter().filter(|c| **c == b'/').count();
    e.symlink
        .as_ref()
        .is_some_and(|s| name.len() + size(s) > 100)
}

fn is_moved(e: &New) -> bool {
    e.mode & libc::S_IFMT == libc::S_IFDIR && e.pathname.ends_with(b"rr_moved")
}

/// Its type, its contents, and where a link points
type FileInImage = (u32, Vec<u8>, Option<Vec<u8>>);

/// Where libarchive cannot write one it can read ours at least.
fn check_image((image, error): &Written, entries: &[New]) -> Result<(), String> {
    if let Some(e) = error {
        let is_known = |known: &&str| e.contains(known);
        let known = [
            "longer than 240 bytes",
            "duplicate entries",
            "is not directory",
            "cannot be converted",
            // Two of the same name are too deep.
            "Unable to insert rr_moved entry",
        ];
        assert!(known.iter().any(is_known), "{e}, {entries:#?}");
        return Ok(());
    }
    let clean = |path: &[u8]| {
        let mut l: Vec<&[u8]> = Vec::new();
        for part in path.split(|c| *c == b'/') {
            match part {
                b"" | b"." => {}
                b".." => drop(l.pop()),
                part => l.push(part),
            }
        }
        l.join(&b'/')
    };
    // The last one of each name, and the directories that are between
    let mut expected = BTreeMap::new();
    for e in entries {
        let path = clean(&e.pathname);
        for (i, _) in path.iter().enumerate().filter(|(_, c)| **c == b'/') {
            expected
                .entry(path[..i].to_vec())
                .or_insert((libc::S_IFDIR, vec![], None));
        }
        let mut data = e.data.clone();
        if !data.is_empty() {
            data.resize(e.size.unwrap_or(0) as usize, 0);
        }
        let kind = if path.is_empty() {
            libc::S_IFDIR
        } else {
            e.mode & libc::S_IFMT
        };
        // Rock Ridge has no path that starts with two slashes.
        let link = e.symlink.as_deref();
        let link = link.map(|l| {
            l.strip_prefix(b"/")
                .filter(|r| r.starts_with(b"/"))
                .unwrap_or(l)
        });
        expected.insert(path, (kind, data, link.map(<[u8]>::to_vec)));
    }

    let mut found = BTreeMap::new();
    let mut last = Vec::new();
    for d in library().read_image(&memfd_with(image)) {
        match d {
            Dump::Entry {
                pathname,
                mode,
                symlink,
                ..
            } => {
                last = clean(&pathname.unwrap());
                found.insert(last.clone(), (mode & libc::S_IFMT, vec![], symlink));
            }
            Dump::Contents(parts, end, None) => {
                let mut data = vec![0; end as usize];
                for (at, part) in parts {
                    data[at as usize..][..part.len()].copy_from_slice(&part);
                }
                found.get_mut(&last).unwrap().1 = data;
            }
            other => panic!("{other:?}, {entries:#?}"),
        }
    }
    // Where the deep ones are, which is not always shown
    for l in [&mut expected, &mut found] {
        l.retain(|path, (mode, ..)| path != b"rr_moved" || *mode != libc::S_IFDIR);
    }
    // Without the directory, as libarchive leaves some of those that moved where they are.
    let text = |l: &BTreeMap<Vec<u8>, FileInImage>| -> Vec<String> {
        let line = |(path, (mode, data, link)): (&Vec<u8>, &FileInImage)| {
            format!(
                "{} {mode:o} {} {:?} {:?}",
                String::from_utf8_lossy(path.rsplit(|c| *c == b'/').next().unwrap()),
                data.len(),
                data.first(),
                link.as_ref().map(|l| String::from_utf8_lossy(l))
            )
        };
        let mut lines: Vec<_> = l.iter().map(line).collect();
        lines.sort();
        lines
    };
    let (found, expected) = (text(&found), text(&expected));
    if found != expected {
        let only = |a: &[String], b: &[String]| -> Vec<String> {
            a.iter().filter(|l| !b.contains(l)).cloned().collect()
        };
        let (more, less) = (only(&found, &expected), only(&expected, &found));
        return Err(format!("not expected: {more:#?}\nmissing: {less:#?}"));
    }
    Ok(())
}

/// All records of a zip archive, without the compressed data and the numbers that depend on its size.
fn zip_records(zip: &[u8]) -> Vec<u8> {
    let number = |at: usize, n: usize| {
        let bytes = zip[at..at + n].iter().rev();
        bytes.fold(0, |v, b| v << 8 | usize::from(*b))
    };
    let mut out = Vec::new();
    let end = zip.len() - 22;
    let mut at = number(end + 16, 4);
    let mut data_end = Vec::new();
    while at < end {
        let size = 46 + number(at + 28, 2) + number(at + 30, 2);
        out.extend_from_slice(&zip[at..at + 20]);
        out.extend_from_slice(&zip[at + 24..at + 42]);
        out.extend_from_slice(&zip[at + 46..at + size]);
        let local = number(at + 42, 4);
        let header = 30 + number(local + 26, 2) + number(local + 28, 2);
        out.extend_from_slice(&zip[local..local + header]);
        let data = local + header + number(at + 20, 4);
        data_end.push(data);
        at += size;
    }
    // Behind each a signature, the checksum, and two sizes, of which the first is that of the compressed data.
    for (i, data) in data_end.iter().enumerate() {
        out.extend_from_slice(&i.to_le_bytes());
        if zip[*data..].starts_with(b"PK\x07\x08") {
            out.extend_from_slice(&zip[*data..data + 8]);
            out.extend_from_slice(&zip[data + 12..data + 16]);
        }
    }
    out.extend_from_slice(&zip[end..end + 16]);
    out
}

/// The file names of `systemd-dissect --make-archive`, and none.
const FORMATS: [Option<&str>; 11] = [
    None,
    Some("x.tar"),
    Some("x.tar.xz"),
    Some("x.tar.bz2"),
    Some("x.tar.zst"),
    Some("x.cpio"),
    Some("x.ar"),
    Some("x.zip"),
    Some("x.tar.gz"),
    Some("x.7z"),
    Some("x.iso"),
];

/// `$FORMAT` for only one of them
#[test]
#[ignore = "wants $LIBARCHIVE"]
fn written_archives() {
    let only = std::env::var("FORMAT").ok().map(|f| {
        let is_it = |name: &Option<&str>| name.is_some_and(|n| n[1..] == f);
        FORMATS.iter().position(is_it).expect("no such $FORMAT")
    });
    in_locales(|locale| {
        let mut r = Random::new(3);
        let mut written = [0; FORMATS.len()];
        let mut n_spoiled = 0;
        let mut n_deep = 0;
        let mut n_links = 0;
        let mut n_crashes = 0;
        'all: for i in 0..count() {
            // The compressors are slow, and have tests of their own.
            let f = if let Some(f) = only {
                f
            } else if r.below(20) == 0 {
                r.below(FORMATS.len())
            } else {
                r.below(2)
            };
            let entries = if FORMATS[f] == Some("x.iso") && r.below(5) > 0 {
                r.image_entries()
            } else {
                r.entries()
            };
            // An image has the time when it was made, in seconds.
            let ((mut theirs, their_error), (mut ours, our_error)) = loop {
                let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
                let theirs = if FORMATS[f] == Some("x.iso") {
                    image_of_library(&entries)
                } else {
                    Some(library().write(FORMATS[f], &entries))
                };
                let ours = write(FORMATS[f], &entries);
                let Some(theirs) = theirs else {
                    // Another file is before the directory for those that are too deep, or a long link ends where its
                    // record does.
                    let is_known = |e: &New| is_moved(e) || is_long_link(e);
                    assert!(entries.iter().any(is_known), "{entries:#?}");
                    check_image(&ours, &entries).unwrap();
                    n_crashes += 1;
                    continue 'all;
                };
                let end = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
                // The clock of time() is behind by a tick.
                let is_same = start.as_secs() == end.as_secs() && start.subsec_millis() > 20;
                if FORMATS[f] != Some("x.iso") || is_same {
                    break (theirs, ours);
                }
            };
            // libarchive forgets its warning if it has just begun with the compression, and goes on with a
            // name that is spoiled.
            let is_name = |e: &String| e.starts_with("A filename cannot");
            if FORMATS[f] == Some("x.7z")
                && their_error != our_error
                && our_error.as_ref().is_some_and(is_name)
            {
                let has_contents =
                    |e: &&New| e.symlink.is_some() || e.size.is_some_and(|size| size > 0);
                let first = entries.iter().find(has_contents);
                assert!(
                    first.is_some_and(|e| !e.pathname.is_ascii()),
                    "{entries:#?}"
                );
                n_spoiled += 1;
                continue;
            }
            // It has directories twice that are too deep even after they moved, and says that it cannot.
            if FORMATS[f] == Some("x.iso")
                && their_error.as_deref() == Some("Unable to insert rr_moved entry")
                && their_error != our_error
            {
                let depth = |e: &New| e.pathname.iter().filter(|c| **c == b'/').count();
                assert!(entries.iter().any(|e| depth(e) >= 14), "{entries:#?}");
                check_image(&(ours, our_error), &entries).unwrap();
                n_deep += 1;
                continue;
            }
            assert_eq!(their_error, our_error, "{:?}, {entries:#?}", FORMATS[f]);
            if our_error.is_none() {
                written[f] += 1;
            }
            // zlib-rs makes other choices than zlib, but the contents have to be the same.
            if FORMATS[f] == Some("x.tar.gz") {
                let plain = |d: &[u8]| library().plain(&memfd_with(d)).unwrap();
                (theirs, ours) = (plain(&theirs), plain(&ours));
            }
            if FORMATS[f] == Some("x.zip") && our_error.is_none() {
                let read = |d: &[u8]| library().read_zip(&memfd_with(d));
                assert_eq!(read(&theirs), read(&ours), "{entries:#?}");
                (theirs, ours) = (zip_records(&theirs), zip_records(&ours));
            }
            // Where libarchive could not convert a name it has only a part of it in GNU.sparse.name: the buffer that it still
            // points to has the shortened one.
            let cut =
                |e: &New| !e.sparse.is_empty() && !e.pathname.is_ascii() && e.pathname.len() >= 100;
            if locale == "C" && entries.iter().any(cut) {
                continue;
            }
            // Where a long link goes on with a slash libarchive loses it.
            if FORMATS[f] == Some("x.iso")
                && our_error.is_none()
                && theirs != ours
                && entries.iter().any(is_long_link)
            {
                assert!(check_image(&(theirs, None), &entries).is_err());
                check_image(&(ours, None), &entries).unwrap();
                n_links += 1;
                continue;
            }
            // Nobody uses what is there after an error.
            if our_error.is_none() && theirs != ours {
                let at = theirs.iter().zip(&ours).take_while(|(a, b)| a == b).count();
                for (name, data) in [("theirs", theirs), ("ours", ours)] {
                    std::fs::write(std::env::temp_dir().join(name), data).unwrap();
                }
                panic!("{i}, {:?} differs at {at}: {entries:#?}", FORMATS[f]);
            }
        }
        println!(
            "{locale}: {} times written, without errors {FORMATS:?} {written:?}, {n_spoiled} names spoiled in 7z, \
             {n_deep} images too deep for libarchive, {n_links} with wrong links, {n_crashes} crashes",
            count()
        );
    });
}
