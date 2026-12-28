//! `src/shared/hwdb-util.c`: compiles the source files to a Patricia trie of all match strings, for efficient lookup.

use std::fs::File;
use std::io::{BufReader, Write};
use std::mem::take;
use std::os::fd::{AsFd, OwnedFd};

use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fchmod, stat};
use nix::unistd::unlink;
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv_full};
use sd_basic::config::UDEVLIBEXECDIR;
use sd_basic::const_concat;
use sd_basic::errno::errno_of;
use sd_basic::fd_util::{AT_FDCWD, fd_reopen};
use sd_basic::fileio::{LONG_LINE_MAX, ReadLineFlags, read_line_full};
use sd_basic::label_util::{LabelFixFlags, label_fix};
use sd_basic::log::{LOG_WARNING, SyntaxLocation};
use sd_basic::mkdir::mkdir_parents_label;
use sd_basic::path_util::empty_or_root_harder_to_null;
use sd_basic::path_util::{
    PathStartsWithFlags, empty_to_root, path_join, path_make_absolute_cwd, path_simplify,
    path_startswith_full,
};
use sd_basic::time::timespec_load;
use sd_basic::tmpfile_util::{
    LinkTmpfileFlags, TmpfileCleanup, link_tmpfile, open_tmpfile_linkable,
};
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_info, log_syntax};
use sd_shared::build::PROJECT_VERSION;
use sd_shared::verbs::should_bypass;

use crate::Hwdb;
use crate::hwdb_internal::{
    HWDB_BIN_PATHS, TRIE_CHILD_ENTRY_SIZE, TRIE_HEADER_SIZE, TRIE_NODE_SIZE, TRIE_VALUE_ENTRY_SIZE,
    TRIE_VALUE_ENTRY2_SIZE, TrieHeader, TrieValueEntry, write_child_entry, write_node,
};
use crate::strbuf::Strbuf;

const CONF_FILE_DIRS: [&str; 2] = ["/etc/udev/hwdb.d", const_concat!(UDEVLIBEXECDIR, "/hwdb.d")];

/// Offsets are those of the string buffer until the trie is stored.
#[derive(Default)]
struct TrieNode {
    /// The common part of everything below.
    prefix_off: usize,
    /// Ordered by character.
    children: Vec<(u8, Box<TrieNode>)>,
    /// Ordered by key.
    values: Vec<TrieValueEntry>,
}

struct Trie {
    root: TrieNode,
    strings: Strbuf,
    nodes_count: usize,
    children_count: usize,
    values_count: usize,
}

/// Where a property comes from.
#[derive(Clone, Copy)]
struct Origin<'a> {
    filename: &'a str,
    file_priority: u16,
    line_number: u32,
}

impl Origin<'_> {
    fn syntax(&self) -> SyntaxLocation<'_> {
        SyntaxLocation {
            config_file: Some(self.filename),
            config_line: self.line_number,
            ..Default::default()
        }
    }
}

impl Trie {
    fn new() -> Self {
        Self {
            root: TrieNode::default(),
            strings: Strbuf::new(),
            nodes_count: 1,
            children_count: 0,
            values_count: 0,
        }
    }

    fn insert(
        &mut self,
        mut search: &[u8],
        key: &[u8],
        value: &[u8],
        origin: Origin,
        compat: bool,
    ) {
        let mut node = &mut self.root;
        loop {
            let prefix = self.strings.get(node.prefix_off);
            let p = prefix
                .iter()
                .zip(search)
                .take_while(|(a, b)| a == b)
                .count();
            if let Some(&c) = prefix.get(p) {
                // Split the node. What it had belongs to the child now.
                let prefix = prefix[..p].to_vec();
                let child = TrieNode {
                    prefix_off: node.prefix_off + p + 1,
                    ..take(node)
                };
                node.prefix_off = self.strings.add_string(&prefix);
                node.children.push((c, Box::new(child)));
                self.children_count += 1;
                self.nodes_count += 1;
            }

            let Some((c, rest)) = search[p..].split_first() else {
                break;
            };
            search = rest;
            match node.children.binary_search_by_key(c, |i| i.0) {
                Ok(i) => node = &mut node.children[i].1,
                Err(i) => {
                    let child = TrieNode {
                        prefix_off: self.strings.add_string(search),
                        ..Default::default()
                    };
                    node.children.insert(i, (*c, Box::new(child)));
                    self.children_count += 1;
                    self.nodes_count += 1;
                    node = &mut node.children[i].1;
                    break;
                }
            }
        }

        let entry = TrieValueEntry {
            key_off: self.strings.add_string(key) as u64,
            value_off: self.strings.add_string(value) as u64,
            filename_off: if compat {
                0
            } else {
                self.strings.add_string(origin.filename.as_bytes()) as u64
            },
            line_number: origin.line_number,
            file_priority: origin.file_priority,
        };
        match node
            .values
            .binary_search_by(|v| self.strings.get(v.key_off as usize).cmp(key))
        {
            // The same property for the same match string. Files are processed in order, the last one wins.
            Ok(i) => node.values[i] = entry,
            Err(i) => {
                node.values.insert(i, entry);
                self.values_count += 1;
            }
        }
    }

    fn insert_data(&mut self, match_list: &[Vec<u8>], line: &[u8], origin: Origin, compat: bool) {
        let text = String::from_utf8_lossy;
        let is_blank = |c: Option<&u8>| matches!(c, Some(b' ' | b'\t'));

        let Some(equal) = line.iter().position(|c| *c == b'=') else {
            log_syntax!(
                origin.syntax(),
                LOG_WARNING,
                "Key-value pair expected but got \"{}\", ignoring.",
                text(line)
            );
            return;
        };
        let (mut key, value) = (&line[..equal], &line[equal + 1..]);
        while is_blank(key.first()) && is_blank(key.get(1)) {
            key = &key[1..];
        }
        if key.len() <= 1 {
            log_syntax!(
                origin.syntax(),
                LOG_WARNING,
                "Empty key in \"{}={}\", ignoring.",
                text(key),
                text(value)
            );
            return;
        }

        for entry in match_list {
            self.insert(entry, key, value, origin, compat);
        }
    }

    fn import_file(
        &mut self,
        fd: &OwnedFd,
        filename: &str,
        file_priority: u16,
        compat: bool,
    ) -> Result {
        enum State {
            None,
            Match,
            Data,
        }

        let mut f = BufReader::new(File::from(fd_reopen(
            fd.as_fd(),
            OFlag::O_RDONLY | OFlag::O_CLOEXEC,
        )?));
        let mut state = State::None;
        let mut match_list: Vec<Vec<u8>> = Vec::new();
        let mut origin = Origin {
            filename,
            file_priority,
            line_number: 0,
        };

        while let Some(mut line) = read_line_full(&mut f, LONG_LINE_MAX, ReadLineFlags::NOT_A_TTY)?
        {
            origin.line_number += 1;
            if line.first() == Some(&b'#') {
                continue;
            }
            if let Some(comment) = line.iter().position(|c| *c == b'#') {
                line.truncate(comment);
            }
            // Unlike for the standard library, a vertical tab is white space.
            let len = line
                .iter()
                .rposition(|c| !matches!(c, b' ' | b'\t'..=b'\r'))
                .map_or(0, |p| p + 1);
            line.truncate(len);
            let indented = line.first() == Some(&b' ');
            let text = || String::from_utf8_lossy(&line);

            match state {
                State::None if line.is_empty() => {}
                State::None if indented => log_syntax!(
                    origin.syntax(),
                    LOG_WARNING,
                    "Match expected but got indented property \"{}\", ignoring line.",
                    text()
                ),
                State::None => {
                    state = State::Match;
                    match_list.push(line);
                }

                State::Match if line.is_empty() => {
                    log_syntax!(
                        origin.syntax(),
                        LOG_WARNING,
                        "Property expected, ignoring record with no properties."
                    );
                    state = State::None;
                    match_list.clear();
                }
                State::Match if !indented => match_list.push(line),
                State::Match => {
                    state = State::Data;
                    self.insert_data(&match_list, &line, origin, compat);
                }

                State::Data if line.is_empty() => {
                    state = State::None;
                    match_list.clear();
                }
                State::Data if !indented => {
                    log_syntax!(
                        origin.syntax(),
                        LOG_WARNING,
                        "Property or empty line expected, got \"{}\", ignoring record.",
                        text()
                    );
                    state = State::None;
                    match_list.clear();
                }
                State::Data => self.insert_data(&match_list, &line, origin, compat),
            }
        }

        if matches!(state, State::Match) {
            log_syntax!(
                origin.syntax(),
                LOG_WARNING,
                "Property expected, ignoring record with no properties."
            );
        }
        Ok(())
    }

    fn store(&self, filename: &str, compat: bool) -> Result {
        let value_entry_size = if compat {
            TRIE_VALUE_ENTRY_SIZE
        } else {
            TRIE_VALUE_ENTRY2_SIZE
        };
        let nodes_size = self.nodes_count * TRIE_NODE_SIZE
            + self.children_count * TRIE_CHILD_ENTRY_SIZE
            + self.values_count * value_entry_size;
        let strings_off = TRIE_HEADER_SIZE + nodes_size;

        let mut out = vec![0; TRIE_HEADER_SIZE];
        out.reserve_exact(nodes_size + self.strings.buf.len());
        let nodes_root_off = store_nodes(&mut out, &self.root, strings_off as u64, compat);
        out.extend_from_slice(&self.strings.buf);

        let header = TrieHeader {
            tool_version: PROJECT_VERSION.into(),
            file_size: out.len() as u64,
            header_size: TRIE_HEADER_SIZE as u64,
            node_size: TRIE_NODE_SIZE as u64,
            child_entry_size: TRIE_CHILD_ENTRY_SIZE as u64,
            value_entry_size: value_entry_size as u64,
            nodes_root_off,
            nodes_len: nodes_size as u64,
            strings_len: self.strings.buf.len() as u64,
        };
        out[..TRIE_HEADER_SIZE].copy_from_slice(&header.to_bytes());

        let (fd, tmp) = open_tmpfile_linkable(filename, OFlag::O_WRONLY | OFlag::O_CLOEXEC)?;
        let mut tmp = TmpfileCleanup::new(AT_FDCWD, tmp);
        fchmod(&fd, Mode::from_bits_truncate(0o444))?;
        let mut f = File::from(fd);
        f.write_all(&out).map_err(|e| errno_of(&e))?;
        link_tmpfile(
            f.as_fd(),
            tmp.path(),
            filename,
            LinkTmpfileFlags::REPLACE | LinkTmpfileFlags::SYNC,
        )?;
        tmp.disarm();

        log_debug!("=== trie on-disk ===");
        log_debug!("filename:         {filename}");
        log_debug!("size:             {:8} bytes", out.len());
        log_debug!("header:           {TRIE_HEADER_SIZE:8} bytes");
        for (what, count, size) in [
            ("nodes:", self.nodes_count, TRIE_NODE_SIZE),
            (
                "child pointers:",
                self.children_count,
                TRIE_CHILD_ENTRY_SIZE,
            ),
            ("value pointers:", self.values_count, value_entry_size),
        ] {
            log_debug!("{what:<16}  {:8} bytes ({count:8})", count * size);
        }
        log_debug!("string store:     {:8} bytes", self.strings.buf.len());
        log_debug!("strings start:    {strings_off:8}");
        Ok(())
    }
}

/// Children come before their parents. Returns the offset of the node.
fn store_nodes(out: &mut Vec<u8>, node: &TrieNode, strings_off: u64, compat: bool) -> u64 {
    let children: Vec<(u8, u64)> = node
        .children
        .iter()
        .map(|(c, child)| (*c, store_nodes(out, child, strings_off, compat)))
        .collect();

    let node_off = out.len() as u64;
    write_node(
        out,
        strings_off + node.prefix_off as u64,
        children.len() as u8,
        node.values.len() as u64,
    );
    for (c, child_off) in children {
        write_child_entry(out, c, child_off);
    }
    for v in &node.values {
        let v = TrieValueEntry {
            key_off: strings_off + v.key_off,
            value_off: strings_off + v.value_off,
            filename_off: strings_off + v.filename_off,
            ..*v
        };
        v.write(out, compat);
    }
    node_off
}

/// Compiles hwdb.bin, by default in /etc/udev. With `strict`, a file that cannot be read is an error. With `compat`
/// the database does not tell where properties come from, which is what 'udevadm hwdb' writes.
pub fn hwdb_update(
    root: Option<&str>,
    hwdb_bin_dir: Option<&str>,
    strict: bool,
    compat: bool,
) -> Result {
    let root = empty_or_root_harder_to_null(root).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to determine if '{}' points to the root directory",
            root.unwrap_or_default()
        )
    })?;
    let root_abs = match root {
        Some(root) => {
            let root_abs = path_make_absolute_cwd(root)
                .map_err(|e| log_error_errno!(e, "Failed to make '{root}' absolute"))?;
            Some(path_simplify(&root_abs))
        }
        None => None,
    };
    let root_abs = root_abs.as_deref();
    let hwdb_bin = path_join(&[
        root_abs.unwrap_or_default(),
        hwdb_bin_dir.unwrap_or("/etc/udev"),
        "hwdb.bin",
    ]);

    let flags = ConfFilesFlags::REGULAR | ConfFilesFlags::FILTER_MASKED | ConfFilesFlags::WARN;
    let files = conf_files_list_strv_full(Some(".hwdb"), root_abs, flags, &CONF_FILE_DIRS)
        .map_err(|e| log_error_errno!(e, "Failed to enumerate hwdb files"))?;
    if files.is_empty() {
        match unlink(hwdb_bin.as_str()) {
            Ok(()) => log_info!("No hwdb files found, compiled hwdb database {hwdb_bin} removed."),
            Err(Errno::ENOENT) => log_info!("No hwdb files found, skipping."),
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to remove compiled hwdb database {hwdb_bin}"
                ));
            }
        }
        return Ok(());
    }

    let mut trie = Trie::new();
    let mut ret = Ok(());
    let mut file_priority = 0u16;
    for c in &files {
        log_debug!(
            "Reading file \"{}\" -> \"{}\"",
            c.original_path,
            c.resolved_path
        );
        let path_in_root = path_startswith_full(
            &c.original_path,
            empty_to_root(root_abs),
            PathStartsWithFlags::RETURN_LEADING_SLASH,
        )
        .unwrap_or(&c.original_path);

        file_priority = file_priority.wrapping_add(1);
        let fd = c.fd.as_ref().ok_or(Errno::EBADF)?;
        ret = ret.and(trie.import_file(fd, path_in_root, file_priority, compat));
    }

    log_debug!("=== trie in-memory ===");
    for (what, count, size) in [
        ("nodes:", trie.nodes_count, size_of::<TrieNode>()),
        (
            "children arrays:",
            trie.children_count,
            size_of::<(u8, Box<TrieNode>)>(),
        ),
        (
            "values arrays:",
            trie.values_count,
            size_of::<TrieValueEntry>(),
        ),
    ] {
        log_debug!("{what:<16}  {:8} bytes ({count:8})", count * size);
    }
    let strings = &trie.strings;
    log_debug!("strings:          {:8} bytes", strings.buf.len());
    log_debug!(
        "strings incoming: {:8} bytes ({:8})",
        strings.in_len,
        strings.in_count
    );
    log_debug!(
        "strings dedup'ed: {:8} bytes ({:8})",
        strings.dedup_len,
        strings.dedup_count
    );

    let _ = mkdir_parents_label(&hwdb_bin, 0o755);
    trie.store(&hwdb_bin, compat)
        .map_err(|e| log_error_errno!(e, "Failed to write database {hwdb_bin}"))?;
    label_fix(&hwdb_bin, LabelFixFlags::empty())?;

    if strict { ret } else { Ok(()) }
}

pub fn hwdb_query(modalias: &str, root: Option<&str>) -> Result {
    let mut hwdb = match root.filter(|r| !r.is_empty()) {
        Some(root) => {
            let mut r = Err(Errno::ENOENT);
            for path in HWDB_BIN_PATHS {
                r = Hwdb::new_from_path(&path_join(&[root, path]));
                if r.is_ok() {
                    break;
                }
            }
            r?
        }
        None => Hwdb::new()?,
    };

    // The output has to be what is in the database, byte for byte.
    let mut stdout = sd_basic::stdio::stdout();
    if hwdb.seek(modalias).is_ok() {
        while let Ok(Some((key, value))) = hwdb.enumerate() {
            let _ = stdout.write_all(&[key, b"=", value, b"\n"].concat());
        }
    }
    Ok(())
}

/// Whether the database on disk is not the one that was opened.
pub fn hwdb_should_reload(hwdb: Option<&Hwdb>) -> bool {
    let Some(hwdb) = hwdb else { return false };
    match HWDB_BIN_PATHS.iter().find_map(|p| stat(*p).ok()) {
        Some(st) => mtime(&hwdb.st) != mtime(&st),
        None => true,
    }
}

fn mtime(st: &nix::sys::stat::FileStat) -> sd_basic::time::Usec {
    timespec_load(&libc::timespec {
        tv_sec: st.st_mtime,
        tv_nsec: st.st_mtime_nsec,
    })
}

pub fn hwdb_bypass() -> bool {
    should_bypass("SYSTEMD_HWDB_UPDATE")
}
