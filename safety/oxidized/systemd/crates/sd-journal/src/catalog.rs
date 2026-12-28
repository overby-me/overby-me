//! The message catalog: longer explanations of messages, by message ID and language.

use std::cmp::Ordering;
use std::ffi::CStr;
use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::os::fd::{AsFd, BorrowedFd};

use indexmap::IndexMap;
use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fchmod, fstat};
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv_full};
use sd_basic::config::SYSTEMD_CATALOG_DIR;
use sd_basic::const_concat;
use sd_basic::errno::errno_of;
use sd_basic::fd_util::{AT_FDCWD, format_proc_fd_path};
use sd_basic::fileio::{LONG_LINE_MAX, ReadLineFlags, read_line_full};
use sd_basic::id128::{Id128, sd_id128_from_string};
use sd_basic::log::{LOG_ERR, LOG_NOTICE};
use sd_basic::mkdir::mkdir_parents;
use sd_basic::string_util::{COMMENTS, NEWLINE, WHITESPACE, strstrip};
use sd_basic::tmpfile_util::{TmpfileCleanup, fopen_temporary};
use sd_basic::{
    Errno, Result, log_debug, log_error, log_error_errno, log_full_errno, log_info, log_warning,
};

pub const CATALOG_DATABASE: &str = "/var/lib/systemd/catalog/database";

const CATALOG_FILE_DIRS: [&str; 2] = [
    "/usr/local/lib/systemd/catalog/",
    const_concat!(SYSTEMD_CATALOG_DIR, "/"),
];

const CATALOG_SIGNATURE: &[u8; 8] = b"RHHHKSLP";

/// Signature, compatible flags, incompatible flags, size of the header, number and size of items
const HEADER_SIZE: usize = 40;
const HEADER_INCOMPATIBLE_FLAGS: usize = 12;
const HEADER_HEADER_SIZE: usize = 16;
const HEADER_N_ITEMS: usize = 24;
const HEADER_CATALOG_ITEM_SIZE: usize = 32;

/// ID, language, and offset of the text in the strings
const ITEM_SIZE: usize = 56;
const ITEM_LANGUAGE: usize = 16;
const ITEM_OFFSET: usize = 48;
const LANGUAGE_SIZE: usize = ITEM_OFFSET - ITEM_LANGUAGE;

/// The entries by ID and language, which is empty for the default one
pub type Catalog = IndexMap<(Id128, String), Vec<u8>>;

/// `src/basic/strbuf.c`: strings one after the other, but a string that is there already, or is the tail of one,
/// is not added again.
struct Strbuf {
    buf: Vec<u8>,
    nodes: Vec<StrbufNode>,
}

#[derive(Default)]
struct StrbufNode {
    value_off: usize,
    value_len: usize,
    /// Ordered by character
    children: Vec<(u8, usize)>,
}

impl Strbuf {
    fn new() -> Self {
        Self {
            buf: vec![0],
            nodes: vec![StrbufNode::default()],
        }
    }

    /// Returns the offset of the string.
    fn add_string(&mut self, s: &[u8]) -> usize {
        let mut node = 0;
        // Starts from the last character, to find matching tails. At the latest the string itself is one.
        let mut depth = 0;
        loop {
            let n = &self.nodes[node];
            if n.value_len >= s.len() {
                let off = n.value_off + n.value_len - s.len();
                if depth == s.len() || self.buf[off..].starts_with(s) {
                    return off;
                }
            }

            let c = s[s.len() - 1 - depth];
            match n.children.binary_search_by_key(&c, |i| i.0) {
                Ok(i) => node = n.children[i].1,
                Err(i) => {
                    let new = self.nodes.len();
                    self.nodes[node].children.insert(i, (c, new));
                    let value_off = self.buf.len();
                    self.buf.extend_from_slice(s);
                    self.buf.push(0);
                    self.nodes.push(StrbufNode {
                        value_off,
                        value_len: s.len(),
                        children: Vec::new(),
                    });
                    return value_off;
                }
            }
            depth += 1;
        }
    }
}

/// Splits off a line of the headers, `None` at the end of them.
fn next_header(s: &[u8]) -> Option<&[u8]> {
    match s.iter().position(|c| *c == b'\n') {
        None | Some(0) => None,
        Some(e) => Some(&s[e + 1..]),
    }
}

/// Headers and body
fn split_headers(s: &[u8]) -> (&[u8], &[u8]) {
    let mut body = s;
    while let Some(next) = next_header(body) {
        body = next;
    }
    s.split_at(s.len() - body.len())
}

fn combine_entries(one: &[u8], two: &[u8]) -> Vec<u8> {
    let (h1, b1) = split_headers(one);
    let (h2, b2) = split_headers(two);
    // Those of `two` will only be found if not present in `one`.
    [h1, h2, if b1.is_empty() { b2 } else { b1 }].concat()
}

fn finish_item(h: &mut Catalog, id: Id128, language: Option<&str>, payload: &[u8]) -> Result {
    let language = language.unwrap_or_default();
    if language.len() >= LANGUAGE_SIZE {
        return Err(Errno::EINVAL);
    }
    let key = (id, language.into());
    let combined = match h.get(&key) {
        Some(prev) => combine_entries(payload, prev),
        None => payload.into(),
    };
    h.insert(key, combined);
    Ok(())
}

/// The language in names like `systemd.de.catalog`
pub fn catalog_file_lang(filename: &str) -> Option<&str> {
    let end = filename.strip_suffix(".catalog")?;
    let i = end.rfind(['.', '/'])?;
    let lang = &end[i + 1..];
    (end.as_bytes()[i] == b'.' && !lang.is_empty() && lang.len() < LANGUAGE_SIZE).then_some(lang)
}

/// `None` if it is the default one of the file.
fn catalog_entry_lang(
    filename: &str,
    line: u32,
    t: &str,
    deflang: Option<&str>,
) -> Result<Option<String>> {
    if t.len() < 2 {
        log_error!("[{filename}:{line}] Language too short.");
        return Err(Errno::EINVAL);
    }
    if t.len() >= LANGUAGE_SIZE {
        log_error!("[{filename}:{line}] language too long.");
        return Err(Errno::EINVAL);
    }

    if let Some(deflang) = deflang {
        if t == deflang {
            log_warning!("[{filename}:{line}] language specified unnecessarily");
            return Ok(None);
        }
        log_warning!("[{filename}:{line}] language differs from default for file");
    }

    Ok(Some(t.into()))
}

/// The ID in `-- ID` and `-- ID LANGUAGE`, and what follows it
fn parse_entry_line(line: &[u8]) -> Option<(Id128, Option<&[u8]>)> {
    let line = line.strip_prefix(b"-- ")?;
    let (id, rest) = line.split_at_checked(Id128::STRING_LEN)?;
    let rest = match rest {
        [] => None,
        [b' ', rest @ ..] => Some(rest),
        _ => return None,
    };
    Some((
        sd_id128_from_string(std::str::from_utf8(id).ok()?).ok()?,
        rest,
    ))
}

/// `fd` may be opened with `O_PATH`.
pub fn catalog_import_file(h: &mut Catalog, fd: BorrowedFd<'_>, path: &str) -> Result {
    let f = File::open(format_proc_fd_path(fd))
        .map_err(|e| log_error_errno!(errno_of(&e), "Failed to open file {path}"))?;
    let mut f = BufReader::new(f);

    let deflang = catalog_file_lang(path);
    if let Some(deflang) = deflang {
        log_debug!("File {path} has language {deflang}.");
    }

    let no_payload = |n: u32| {
        log_error!("[{path}:{n}] No payload text.");
        Err(Errno::EINVAL)
    };

    let mut payload = Vec::new();
    let mut n = 0;
    let mut entry: Option<(Id128, Option<String>)> = None;
    let mut empty_line = true;
    while let Some(line) = read_line_full(&mut f, LONG_LINE_MAX, ReadLineFlags::empty())
        .map_err(|e| log_error_errno!(e, "Failed to read file {path}"))?
    {
        n += 1;

        let Some(first) = line.first() else {
            empty_line = true;
            continue;
        };
        if COMMENTS.as_bytes().contains(first) {
            continue;
        }

        if empty_line && let Some((id, language)) = parse_entry_line(&line) {
            if let Some((id, lang)) = entry.take() {
                if payload.is_empty() {
                    return no_payload(n);
                }
                finish_item(h, id, lang.as_deref().or(deflang), &payload)?;
                payload.clear();
            }

            let lang = match language {
                Some(t) => {
                    catalog_entry_lang(path, n, strstrip(&String::from_utf8_lossy(t)), deflang)?
                }
                None => None,
            };
            entry = Some((id, lang));
            empty_line = false;
            continue;
        }

        if entry.is_none() {
            log_error!("[{path}:{n}] Got payload before ID.");
            return Err(Errno::EINVAL);
        }

        if empty_line {
            payload.push(b'\n');
        }
        payload.extend_from_slice(&line);
        payload.push(b'\n');
        empty_line = false;
    }

    if let Some((id, lang)) = entry {
        if payload.is_empty() {
            return no_payload(n);
        }
        finish_item(h, id, lang.as_deref().or(deflang), &payload)?;
    }
    Ok(())
}

/// Returns the size of the database.
fn write_catalog(database: &str, strings: &[u8], items: &[u8]) -> Result<usize> {
    mkdir_parents(database, 0o755)
        .map_err(|e| log_error_errno!(e, "Failed to create parent directories of {database}"))?;

    let (w, p) = fopen_temporary(database)
        .map_err(|e| log_error_errno!(e, "Failed to open database for writing: {database}"))?;
    let mut cleanup = TmpfileCleanup::new(AT_FDCWD, Some(p.clone()));
    let mut w = BufWriter::new(w);

    let mut header = Vec::with_capacity(HEADER_SIZE);
    header.extend_from_slice(CATALOG_SIGNATURE);
    header.extend_from_slice(&[0; 8]);
    for v in [HEADER_SIZE, items.len() / ITEM_SIZE, ITEM_SIZE] {
        header.extend_from_slice(&(v as u64).to_le_bytes());
    }

    for (data, what) in [
        (&header[..], "header"),
        (items, "database"),
        (strings, "strings"),
    ] {
        if w.write_all(data).is_err() {
            log_error!("{p}: failed to write {what}.");
            return Err(Errno::EIO);
        }
    }
    w.flush()
        .map_err(|e| log_error_errno!(errno_of(&e), "{p}: failed to write database"))?;

    let _ = fchmod(w.get_ref(), Mode::from_bits_truncate(0o644));

    std::fs::rename(&p, database)
        .map_err(|e| log_error_errno!(errno_of(&e), "rename ({p} -> {database}) failed"))?;
    cleanup.disarm();
    Ok(header.len() + items.len() + strings.len())
}

/// Compiles the catalog files of `dirs`, by default those of the system, into a database.
pub fn catalog_update(database: &str, root: Option<&str>, dirs: Option<&[&str]>) -> Result {
    let flags = ConfFilesFlags::REGULAR | ConfFilesFlags::FILTER_MASKED | ConfFilesFlags::WARN;
    let files = conf_files_list_strv_full(
        Some(".catalog"),
        root,
        flags,
        dirs.unwrap_or(&CATALOG_FILE_DIRS),
    )
    .map_err(|e| log_error_errno!(e, "Failed to get catalog files"))?;

    let mut h = Catalog::new();
    for c in &files {
        log_debug!(
            "Reading file: '{}' -> '{}'",
            c.original_path,
            c.resolved_path
        );
        c.fd.as_ref()
            .ok_or(Errno::ENOENT)
            .and_then(|fd| catalog_import_file(&mut h, fd.as_fd(), &c.original_path))
            .map_err(|e| log_error_errno!(e, "Failed to import file '{}'", c.original_path))?;
    }

    if h.is_empty() {
        log_info!("No items in catalog.");
        return Ok(());
    }

    log_debug!("Found {} items in catalog.", h.len());

    let mut sb = Strbuf::new();
    let mut items: Vec<_> = h
        .iter()
        .map(|((id, language), payload)| (id, language, sb.add_string(payload) as u64))
        .collect();
    items.sort_by_key(|i| (i.0, i.1));

    let mut data = Vec::with_capacity(items.len() * ITEM_SIZE);
    for (id, language, offset) in items {
        data.extend_from_slice(&id.bytes);
        data.extend_from_slice(language.as_bytes());
        data.resize(data.len() + LANGUAGE_SIZE - language.len(), 0);
        data.extend_from_slice(&offset.to_le_bytes());
    }

    let sz = write_catalog(database, &sb.buf, &data)
        .map_err(|e| log_error_errno!(e, "Failed to write {database}"))?;

    log_debug!(
        "{database}: wrote {} items, with {} bytes of strings, {sz} total size.",
        h.len(),
        sb.buf.len()
    );
    Ok(())
}

/// A database, mapped into memory
struct Database {
    p: *mut libc::c_void,
    size: usize,
    header_size: usize,
    n_items: usize,
    item_size: usize,
    /// Where the strings start
    strings: usize,
}

impl Database {
    fn open(database: &str) -> Result<Self> {
        let fd = nix::fcntl::open(database, OFlag::O_RDONLY | OFlag::O_CLOEXEC, Mode::empty())?;
        let size = usize::try_from(fstat(&fd)?.st_size)
            .ok()
            .ok_or(Errno::EINVAL)?;
        if size < HEADER_SIZE {
            return Err(Errno::EINVAL);
        }

        // SAFETY: a new mapping, which does not replace any other.
        let p = unsafe {
            use std::os::fd::AsRawFd;
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(Errno::last());
        }
        let mut db = Self {
            p,
            size,
            header_size: 0,
            n_items: 0,
            item_size: 0,
            strings: 0,
        };

        let data = db.data();
        let number = |at: usize| {
            usize::try_from(read_u64(data, at))
                .ok()
                .ok_or(Errno::EBADMSG)
        };
        let (header_size, n_items) = (number(HEADER_HEADER_SIZE)?, number(HEADER_N_ITEMS)?);
        let item_size = number(HEADER_CATALOG_ITEM_SIZE)?;
        let strings = item_size
            .checked_mul(n_items)
            .and_then(|n| n.checked_add(header_size));
        if !data.starts_with(CATALOG_SIGNATURE)
            || header_size < HEADER_SIZE
            || item_size < ITEM_SIZE
            || data[HEADER_INCOMPATIBLE_FLAGS..HEADER_HEADER_SIZE] != [0; 4]
            || n_items == 0
            || strings.is_none_or(|n| n > size)
        {
            return Err(Errno::EBADMSG);
        }
        (db.header_size, db.n_items, db.item_size) = (header_size, n_items, item_size);
        db.strings = strings.ok_or(Errno::EBADMSG)?;
        Ok(db)
    }

    fn data(&self) -> &[u8] {
        // SAFETY: mapped for as long as `self` exists.
        unsafe { std::slice::from_raw_parts(self.p.cast(), self.size) }
    }

    fn item(&self, i: usize) -> &[u8] {
        &self.data()[self.header_size + i * self.item_size..][..ITEM_SIZE]
    }

    fn item_id(&self, i: usize) -> Id128 {
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&self.item(i)[..ITEM_LANGUAGE]);
        Id128::from_bytes(bytes)
    }

    fn item_language(&self, i: usize) -> &[u8] {
        until_nul(&self.item(i)[ITEM_LANGUAGE..ITEM_OFFSET])
    }

    fn search(&self, id: Id128, language: &[u8]) -> Option<usize> {
        let (mut l, mut u) = (0, self.n_items);
        while l < u {
            let i = l + (u - l) / 2;
            match id
                .cmp(&self.item_id(i))
                .then_with(|| language.cmp(self.item_language(i)))
            {
                Ordering::Less => u = i,
                Ordering::Greater => l = i + 1,
                Ordering::Equal => return Some(i),
            }
        }
        None
    }

    /// The text, in the language of `LC_MESSAGES` if there is one.
    fn find_id(&self, id: Id128) -> Option<&[u8]> {
        // SAFETY: only asks for the locale, which stays valid until it is changed.
        let loc = unsafe { libc::setlocale(libc::LC_MESSAGES, std::ptr::null()) };
        let loc = if loc.is_null() {
            b""
        } else {
            // SAFETY: not NULL, hence a string that stays as it is until the locale is changed.
            unsafe { CStr::from_ptr(loc) }.to_bytes()
        };

        let mut f = None;
        if !matches!(loc, b"" | b"C" | b"POSIX") {
            let language = loc
                .split(|c| matches!(c, b'.' | b'@'))
                .next()
                .unwrap_or_default();
            if language.len() >= LANGUAGE_SIZE {
                log_debug!(
                    "LC_MESSAGES value too long, ignoring: \"{}\"",
                    String::from_utf8_lossy(language)
                );
            } else {
                f = self.search(id, language).or_else(|| {
                    let e = language.iter().position(|c| *c == b'_')?;
                    self.search(id, &language[..e])
                });
            }
        }

        let f = f.or_else(|| self.search(id, b""))?;
        let offset = usize::try_from(read_u64(self.item(f), ITEM_OFFSET))
            .ok()?
            .checked_add(self.strings)?;
        let s = self.data().get(offset..)?;
        s.contains(&0).then(|| until_nul(s))
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        // SAFETY: the mapping is ours, and all references to it borrow `self`.
        unsafe { libc::munmap(self.p, self.size) };
    }
}

fn read_u64(data: &[u8], at: usize) -> u64 {
    let mut b = [0; 8];
    b.copy_from_slice(&data[at..at + 8]);
    u64::from_le_bytes(b)
}

fn until_nul(s: &[u8]) -> &[u8] {
    &s[..s.iter().position(|c| *c == 0).unwrap_or(s.len())]
}

/// The text for a message, in the language of `LC_MESSAGES` if it is there, for which the program has to have called
/// setlocale(). `ENOENT` if there is none.
pub fn catalog_get(database: &str, id: Id128) -> Result<String> {
    let db = Database::open(database)?;
    let s = db.find_id(id).ok_or(Errno::ENOENT)?;
    Ok(String::from_utf8_lossy(s).into_owned())
}

fn find_header<'a>(mut s: &'a [u8], header: &str) -> Option<&'a [u8]> {
    loop {
        if let Some(v) = s.strip_prefix(header.as_bytes()) {
            let start = v
                .iter()
                .position(|c| !WHITESPACE.as_bytes().contains(c))
                .unwrap_or(v.len());
            let v = &v[start..];
            let end = v
                .iter()
                .position(|c| NEWLINE.as_bytes().contains(c))
                .unwrap_or(v.len());
            return Some(&v[..end]);
        }
        s = next_header(s)?;
    }
}

fn dump_catalog_entry(f: &mut dyn Write, id: Id128, s: &[u8], oneline: bool) {
    let r = if oneline {
        let subject = find_header(s, "Subject:").unwrap_or(b"n/a");
        let defined_by = find_header(s, "Defined-By:").unwrap_or(b"n/a");
        f.write_all(
            &[
                format!("{id} ").as_bytes(),
                defined_by,
                b": ",
                subject,
                b"\n",
            ]
            .concat(),
        )
    } else {
        f.write_all(&[format!("-- {id}\n").as_bytes(), s, b"\n"].concat())
    };
    // As usual for output, whoever flushes it checks for errors.
    let _ = r;
}

pub fn catalog_list(f: &mut dyn Write, database: &str, oneline: bool) -> Result {
    let db = Database::open(database)?;

    let mut last_id = None;
    for n in 0..db.n_items {
        let id = db.item_id(n);
        if last_id == Some(id) {
            continue;
        }

        let Some(s) = db.find_id(id) else {
            log_debug!("Skipping catalog item {id} with out-of-bounds string offset.");
            continue;
        };
        dump_catalog_entry(f, id, s, oneline);
        last_id = Some(id);
    }
    Ok(())
}

/// Goes on after an error, and returns the first one.
pub fn catalog_list_items(
    f: &mut dyn Write,
    database: &str,
    oneline: bool,
    items: &[impl AsRef<str>],
) -> Result {
    let mut ret = Ok(());

    for item in items {
        let item = item.as_ref();
        let r = sd_id128_from_string(item)
            .map_err(|e| log_error_errno!(e, "Failed to parse id128 '{item}'"))
            .and_then(|id| {
                let db = Database::open(database);
                let r = db
                    .as_ref()
                    .map_err(|e| *e)
                    .and_then(|db| db.find_id(id).ok_or(Errno::ENOENT));
                let s = r.map_err(|e| {
                    let level = if e == Errno::ENOENT {
                        LOG_NOTICE
                    } else {
                        LOG_ERR
                    };
                    log_full_errno!(level, e, "Failed to retrieve catalog entry for '{item}'")
                })?;
                dump_catalog_entry(f, id, s, oneline);
                Ok(())
            });
        ret = ret.and(r);
    }

    ret
}

#[cfg(test)]
#[path = "tests/catalog.rs"]
mod tests;
