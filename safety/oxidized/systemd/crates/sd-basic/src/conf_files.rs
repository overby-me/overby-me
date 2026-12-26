use crate::chase::{ChaseFlags, chase_and_opendirat_full, chaseat, chaseat_prefix_root};
use crate::dirent_util::read_entries;
use crate::errno::errno_of;
use crate::fd_util::{XAT_FDROOT, fd_get_path};
use crate::fileio::{LONG_LINE_MAX, read_stripped_line, search_and_fopen};
use crate::glyph_util::{Glyph, glyph};
use crate::log::{LOG_DEBUG, LOG_WARNING, log_enabled};
use crate::path_util::{
    empty_or_root_harder_to_null, empty_to_root, is_path, path_equal, path_extract_directory,
    path_extract_filename, path_join, path_make_absolute_cwd, path_simplify, path_startswith,
    path_strv_make_absolute_cwd, skip_leading_slash,
};
use crate::stat_util::{
    FileStat, stat_is_empty, stat_may_be_dev_null, stat_verify_directory, stat_verify_regular,
};
use crate::{Errno, Result};
use nix::dir::Dir;
use nix::fcntl::OFlag;
use nix::sys::stat::{Mode, fstat};
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct ConfFilesFlags: u32 {
        /// Marked as executable, whether or not it is for us.
        const EXECUTABLE = 1 << 0;
        const REGULAR = 1 << 1;
        const DIRECTORY = 1 << 2;
        /// Return filenames instead of paths.
        const BASENAME = 1 << 3;
        /// A symlink to /dev/null hides files of the same name in later directories.
        const FILTER_MASKED_BY_SYMLINK = 1 << 4;
        /// An empty file does.
        const FILTER_MASKED_BY_EMPTY = 1 << 5;
        const FILTER_MASKED = Self::FILTER_MASKED_BY_SYMLINK.bits() | Self::FILTER_MASKED_BY_EMPTY.bits();
        const TRUNCATE_SUFFIX = 1 << 6;
        const WARN = 1 << 7;
        const DONT_PREFIX_ROOT = 1 << 8;
    }
}

use ConfFilesFlags as F;

#[derive(Debug)]
pub struct ConfFile {
    pub filename: String,
    /// The path with the symlinks in its directory resolved.
    pub result: String,
    /// The path without anything resolved.
    pub original_path: String,
    /// The path with all symlinks resolved.
    pub resolved_path: String,
    /// `O_PATH`, `None` if `resolved_path` does not exist.
    pub fd: Option<OwnedFd>,
    pub st: Option<FileStat>,
}

impl ConfFilesFlags {
    fn log_level(self) -> i32 {
        if self.contains(F::WARN) {
            LOG_WARNING
        } else {
            LOG_DEBUG
        }
    }

    fn need_stat(self) -> bool {
        self.intersects(F::FILTER_MASKED | F::REGULAR | F::DIRECTORY | F::EXECUTABLE)
    }

    /// Unsafe symlinks are always dropped, even if nothing about the target is checked.
    fn chase_flags(self) -> ChaseFlags {
        if !self.need_stat() || self.contains(F::FILTER_MASKED_BY_SYMLINK) {
            ChaseFlags::NONEXISTENT
        } else {
            ChaseFlags::empty()
        }
    }
}

/// `None` stands for the root directory of the host.
type Root = Option<(String, OwnedFd)>;

fn root_fd(root: &Root) -> BorrowedFd<'_> {
    root.as_ref().map_or(XAT_FDROOT, |(_, fd)| fd.as_fd())
}

fn root_path(root: &Root) -> &str {
    root.as_ref().map_or("/", |(path, _)| path)
}

fn prepare_root(root: Option<&str>, flags: ConfFilesFlags) -> Result<Root> {
    let level = flags.log_level();
    let root = empty_or_root_harder_to_null(root).map_err(|e| {
        log_full_errno!(
            level,
            e,
            "Failed to determine if '{}' points to the root directory",
            root.unwrap_or("")
        )
    })?;
    let Some(root) = root else { return Ok(None) };
    let root_abs = path_make_absolute_cwd(root)
        .map_err(|e| log_full_errno!(level, e, "Failed to make '{root}' absolute"))?;
    let root_abs = path_simplify(&root_abs);
    let fd = nix::fcntl::open(
        root,
        OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_PATH,
        Mode::empty(),
    )
    .map_err(|e| log_full_errno!(level, e, "Failed to open '{root_abs}'"))?;
    Ok(Some((root_abs, fd)))
}

fn prepare_dirs<T: AsRef<str>>(
    root: &Root,
    dirs: &[T],
    flags: ConfFilesFlags,
) -> Result<Vec<String>> {
    let mut dirs: Vec<String> = dirs.iter().map(|d| d.as_ref().to_owned()).collect();
    // Below a root they are relative to it in any case.
    if root.is_none() {
        path_strv_make_absolute_cwd(&mut dirs).map_err(|e| {
            log_full_errno!(flags.log_level(), e, "Failed to make directories absolute")
        })?;
    }
    Ok(dirs)
}

fn prefix_root(path: &str, root: &str, flags: ConfFilesFlags) -> Result<String> {
    chaseat_prefix_root(path, Some(root)).map_err(|e| {
        log_full_errno!(
            flags.log_level(),
            e,
            "Failed to prefix '{path}' with root '{root}'"
        )
    })
}

fn conf_file_prefix_root(c: &mut ConfFile, root: &str, flags: ConfFilesFlags) -> Result {
    if flags.contains(F::DONT_PREFIX_ROOT) {
        return Ok(());
    }
    c.result = prefix_root(&c.result, root, flags)?;
    c.resolved_path = prefix_root(&c.resolved_path, root, flags)?;
    // Not the result of chaseat().
    c.original_path = path_simplify(&path_join(&[
        empty_to_root(Some(root)),
        skip_leading_slash(&c.original_path),
    ]));
    Ok(())
}

/// Returns the resolved path, and what it refers to. The name is remembered if it is a mask.
fn conf_file_chase_and_verify(
    root: &str,
    rfd: BorrowedFd,
    original_path: &str,
    path: &str,
    name: &str,
    masked: &mut HashSet<String>,
    flags: ConfFilesFlags,
) -> Result<(String, Option<OwnedFd>, Option<FileStat>)> {
    let level = flags.log_level();
    let shown = format!("{root}{}", skip_leading_slash(original_path));

    let c = chaseat(rfd, rfd, path, flags.chase_flags())
        .map_err(|e| log_full_errno!(level, e, "Failed to chase '{shown}'"))?;
    if !c.exists {
        // Below a root directory there may be no device node.
        if flags.contains(F::FILTER_MASKED_BY_SYMLINK)
            && path_equal(skip_leading_slash(&c.path), "dev/null")
        {
            masked.insert(name.into());
            log_debug!("File '{shown}' is a mask (symlink to /dev/null).");
            return Err(Errno::ERFKILL);
        }
        if flags.need_stat() {
            return Err(log_full_errno!(
                level,
                Errno::ENOENT,
                "Failed to chase '{shown}'"
            ));
        }
    }

    let st = match &c.fd {
        Some(fd) => {
            Some(fstat(fd).map_err(|e| log_full_errno!(level, e, "Failed to stat '{shown}'"))?)
        }
        None => None,
    };
    if let Some(st) = &st {
        if flags.contains(F::FILTER_MASKED_BY_SYMLINK) && stat_may_be_dev_null(st) {
            masked.insert(name.into());
            log_debug!("File '{shown}' is a mask (symlink to /dev/null).");
            return Err(Errno::ERFKILL);
        }
        if flags.contains(F::FILTER_MASKED_BY_EMPTY) && stat_is_empty(st) {
            masked.insert(name.into());
            log_debug!("File '{shown}' is a mask (an empty file).");
            return Err(Errno::ERFKILL);
        }
        if flags.contains(F::REGULAR | F::DIRECTORY) {
            if stat_verify_regular(st).is_err() && stat_verify_directory(st).is_err() {
                log_debug!("File '{shown}' is neither a regular file or directory.");
                return Err(Errno::EBADFD);
            }
        } else if flags.contains(F::REGULAR) {
            stat_verify_regular(st)
                .map_err(|e| log_debug_errno!(e, "File '{shown}' is not a regular file"))?;
        } else if flags.contains(F::DIRECTORY) {
            stat_verify_directory(st)
                .map_err(|e| log_debug_errno!(e, "File '{shown}' is not a directory"))?;
        }
        if flags.contains(F::EXECUTABLE) && st.st_mode & 0o111 == 0 {
            log_debug!("File '{shown}' is not marked executable.");
            return Err(Errno::ENOEXEC);
        }
    }
    Ok((c.path, c.fd, st))
}

/// The root is for logging, `rfd` is what counts. The paths in the result are relative to it.
pub fn conf_file_new_at(
    path: &str,
    root: Option<&str>,
    rfd: BorrowedFd,
    flags: ConfFilesFlags,
) -> Result<ConfFile> {
    let level = flags.log_level();
    let mut root = root.map(String::from);
    if root.is_none() && log_enabled(LOG_DEBUG) {
        root = fd_get_path(rfd).ok();
    }
    let root = empty_to_root(root.as_deref());

    let filename = path_extract_filename(path)
        .map_err(|e| log_full_errno!(level, e, "Failed to extract filename from '{path}'"))?;
    let result = match path_extract_directory(path) {
        Err(Errno::EDESTADDRREQ) => filename.clone(),
        Err(e) => {
            return Err(log_full_errno!(
                level,
                e,
                "Failed to extract directory from '{path}'"
            ));
        }
        Ok(dirpath) => {
            let c = chaseat(
                rfd,
                rfd,
                &dirpath,
                ChaseFlags::MUST_BE_DIRECTORY | flags.chase_flags(),
            )
            .map_err(|e| {
                log_full_errno!(
                    level,
                    e,
                    "Failed to chase '{root}{}'",
                    skip_leading_slash(&dirpath)
                )
            })?;
            path_join(&[&c.path, &filename])
        }
    };
    let (resolved_path, fd, st) = conf_file_chase_and_verify(
        root,
        rfd,
        path,
        &result,
        &filename,
        &mut HashSet::new(),
        flags,
    )?;
    Ok(ConfFile {
        filename,
        result,
        original_path: path.into(),
        resolved_path,
        fd,
        st,
    })
}

pub fn conf_file_new(path: &str, root: Option<&str>, flags: ConfFilesFlags) -> Result<ConfFile> {
    let root = prepare_root(root, flags)?;
    let Some((root_abs, rfd)) = &root else {
        let path = path_make_absolute_cwd(path).map_err(|e| {
            log_full_errno!(flags.log_level(), e, "Failed to make '{path}' absolute")
        })?;
        let mut c = conf_file_new_at(&path, None, XAT_FDROOT, flags)?;
        conf_file_prefix_root(&mut c, "", flags)?;
        return Ok(c);
    };
    let mut c = conf_file_new_at(path, Some(root_abs), rfd.as_fd(), flags)?;
    conf_file_prefix_root(&mut c, root_abs, flags)?;
    Ok(c)
}

type Files = BTreeMap<String, ConfFile>;

#[expect(
    clippy::too_many_arguments,
    reason = "upstream's files_add() has the same nine, and there is only one caller"
)]
fn files_add(
    dir: &mut Dir,
    original_dirpath: &str,
    resolved_dirpath: &str,
    root: &str,
    rfd: BorrowedFd,
    files: &mut Files,
    masked: &mut HashSet<String>,
    suffix: Option<&str>,
    flags: ConfFilesFlags,
) -> Result {
    let entries = read_entries(dir).map_err(|e| {
        let dir = skip_leading_slash(original_dirpath);
        log_full_errno!(
            flags.log_level(),
            e,
            "Failed to read directory '{root}{dir}'"
        )
    })?;
    for de in entries {
        let Some(name) = de.name() else { continue };
        let original_path = path_join(&[original_dirpath, name]);
        let shown = skip_leading_slash(&original_path);
        if let Some(suffix) = suffix.filter(|s| !name.ends_with(s)) {
            log_debug!("Skipping file '{root}{shown}', suffix is not '{suffix}'.");
            continue;
        }
        if files.contains_key(name) {
            log_debug!("Skipping overridden file '{root}{shown}'.");
            continue;
        }
        if flags.intersects(F::FILTER_MASKED) && masked.contains(name) {
            log_debug!("File '{root}{shown}' is masked by previous entry.");
            continue;
        }

        let p = path_join(&[resolved_dirpath, name]);
        if let Ok((resolved_path, fd, st)) =
            conf_file_chase_and_verify(root, rfd, &original_path, &p, name, masked, flags)
        {
            let c = ConfFile {
                filename: name.into(),
                result: p,
                original_path,
                resolved_path,
                fd,
                st,
            };
            files.insert(name.into(), c);
        }
    }
    Ok(())
}

/// Returns whether the replacement was used, which it is not if there is one already.
fn insert_replacement(files: &mut Files, c: ConfFile) -> bool {
    if let Some(existing) = files.get(&c.filename) {
        log_debug!(
            "An entry with higher priority '{}' -> '{}' already exists, ignoring the replacement: {}",
            existing.filename,
            existing.result,
            c.original_path
        );
        return false;
    }
    log_debug!("Inserted replacement: '{}' -> '{}'", c.filename, c.result);
    files.insert(c.filename.clone(), c);
    true
}

/// Also returns the name of the replacement if it was used.
fn conf_files_list_impl(
    suffix: Option<&str>,
    root: &str,
    rfd: BorrowedFd,
    flags: ConfFilesFlags,
    dirs: &[impl AsRef<str>],
    replacement: Option<&str>,
) -> Result<(Files, Option<String>)> {
    let mut files = Files::new();
    let mut masked = HashSet::new();
    let mut inserted = None;
    let mut c = match replacement {
        Some(replacement) => Some(conf_file_new_at(
            replacement,
            Some(root),
            rfd,
            flags & F::WARN,
        )?),
        None => None,
    };

    for p in dirs {
        let p = p.as_ref();
        let (path, mut dir) = match chase_and_opendirat_full(rfd, rfd, p, ChaseFlags::empty()) {
            Ok(r) => r,
            Err(e) => {
                if e != Errno::ENOENT {
                    let p = skip_leading_slash(p);
                    log_full_errno!(
                        flags.log_level(),
                        e,
                        "Failed to chase and open directory '{root}{p}', ignoring"
                    );
                }
                continue;
            }
        };
        if let Some(r) =
            c.take_if(|c| path_startswith(&c.result, &path) == Some(c.filename.as_str()))
        {
            let name = r.filename.clone();
            inserted = insert_replacement(&mut files, r).then_some(name);
        }
        let _ = files_add(
            &mut dir,
            p,
            &path,
            root,
            rfd,
            &mut files,
            &mut masked,
            suffix,
            flags,
        );
    }
    if let Some(r) = c {
        let name = r.filename.clone();
        inserted = insert_replacement(&mut files, r).then_some(name);
    }
    Ok((files, inserted))
}

/// Sorted by filename, as all results are.
fn copy_files(
    files: Files,
    suffix: Option<&str>,
    root: Option<&str>,
    flags: ConfFilesFlags,
) -> Result<Vec<String>> {
    let mut results = Vec::new();
    for c in files.into_values() {
        let mut p = match root {
            _ if flags.contains(F::BASENAME) => c.filename,
            Some(root) if !flags.contains(F::DONT_PREFIX_ROOT) => {
                prefix_root(&c.result, root, flags)?
            }
            _ => c.result,
        };
        if let Some(suffix) = suffix.filter(|_| flags.contains(F::TRUNCATE_SUFFIX)) {
            let Some(e) = p.strip_suffix(suffix).map(str::len) else {
                continue;
            };
            p.truncate(e);
        }
        results.push(p);
    }
    Ok(results)
}

fn dump_files(files: Files, root: Option<&str>, flags: ConfFilesFlags) -> Result<Vec<ConfFile>> {
    let mut files: Vec<_> = files.into_values().collect();
    if let Some(root) = root {
        for c in &mut files {
            conf_file_prefix_root(c, root, flags)?;
        }
    }
    Ok(files)
}

/// The files in all the directories, sorted by name. If there are several of the same name, the one
/// in the first directory wins.
pub fn conf_files_list_strv<T: AsRef<str>>(
    suffix: Option<&str>,
    root: Option<&str>,
    flags: ConfFilesFlags,
    dirs: &[T],
) -> Result<Vec<String>> {
    let root = prepare_root(root, flags)?;
    let dirs = prepare_dirs(&root, dirs, flags)?;
    let (files, _) =
        conf_files_list_impl(suffix, root_path(&root), root_fd(&root), flags, &dirs, None)?;
    copy_files(files, suffix, Some(root_path(&root)), flags)
}

pub fn conf_files_list_strv_full<T: AsRef<str>>(
    suffix: Option<&str>,
    root: Option<&str>,
    flags: ConfFilesFlags,
    dirs: &[T],
) -> Result<Vec<ConfFile>> {
    let root = prepare_root(root, flags)?;
    let dirs = prepare_dirs(&root, dirs, flags)?;
    let (files, _) =
        conf_files_list_impl(suffix, root_path(&root), root_fd(&root), flags, &dirs, None)?;
    dump_files(files, Some(root_path(&root)), flags)
}

fn list_at<T: AsRef<str>>(
    suffix: Option<&str>,
    rfd: BorrowedFd,
    flags: ConfFilesFlags,
    dirs: &[T],
) -> Result<Files> {
    let root = if log_enabled(LOG_DEBUG) {
        fd_get_path(rfd).ok()
    } else {
        None
    };
    Ok(conf_files_list_impl(
        suffix,
        empty_to_root(root.as_deref()),
        rfd,
        flags,
        dirs,
        None,
    )?
    .0)
}

/// The paths returned are relative to `rfd`, unless that is `XAT_FDROOT`.
pub fn conf_files_list_strv_at<T: AsRef<str>>(
    suffix: Option<&str>,
    rfd: BorrowedFd,
    flags: ConfFilesFlags,
    dirs: &[T],
) -> Result<Vec<String>> {
    copy_files(list_at(suffix, rfd, flags, dirs)?, suffix, None, flags)
}

pub fn conf_files_list_strv_at_full<T: AsRef<str>>(
    suffix: Option<&str>,
    rfd: BorrowedFd,
    flags: ConfFilesFlags,
    dirs: &[T],
) -> Result<Vec<ConfFile>> {
    dump_files(list_at(suffix, rfd, flags, dirs)?, None, flags)
}

pub fn conf_files_list(
    suffix: Option<&str>,
    root: Option<&str>,
    flags: ConfFilesFlags,
    dir: &str,
) -> Result<Vec<String>> {
    conf_files_list_strv(suffix, root, flags, &[dir])
}

pub fn conf_files_list_full(
    suffix: Option<&str>,
    root: Option<&str>,
    flags: ConfFilesFlags,
    dir: &str,
) -> Result<Vec<ConfFile>> {
    conf_files_list_strv_full(suffix, root, flags, &[dir])
}

pub fn conf_files_list_at(
    suffix: Option<&str>,
    rfd: BorrowedFd,
    flags: ConfFilesFlags,
    dir: &str,
) -> Result<Vec<String>> {
    conf_files_list_strv_at(suffix, rfd, flags, &[dir])
}

pub fn conf_files_list_at_full(
    suffix: Option<&str>,
    rfd: BorrowedFd,
    flags: ConfFilesFlags,
    dir: &str,
) -> Result<Vec<ConfFile>> {
    conf_files_list_strv_at_full(suffix, rfd, flags, &[dir])
}

/// The *.conf files, among which `replacement` takes the place of the one with the same name in
/// its directory. Also returns the path of the replacement if none before it took precedence.
pub fn conf_files_list_with_replacement(
    root: Option<&str>,
    config_dirs: &[impl AsRef<str>],
    replacement: Option<&str>,
) -> Result<(Vec<String>, Option<String>)> {
    let flags = F::REGULAR | F::FILTER_MASKED_BY_SYMLINK | F::WARN;
    let suffix = Some(".conf");
    let root = prepare_root(root, flags)?;
    let dirs = prepare_dirs(&root, config_dirs, flags)?;
    let (files, name) = conf_files_list_impl(
        suffix,
        root_path(&root),
        root_fd(&root),
        flags,
        &dirs,
        replacement,
    )?;
    let inserted = match name.and_then(|name| files.get(&name)) {
        Some(c) => Some(prefix_root(&c.result, root_path(&root), flags)?),
        None => None,
    };
    Ok((
        copy_files(files, suffix, Some(root_path(&root)), flags)?,
        inserted,
    ))
}

/// The *.conf files in the directory `dropin_dirname` below each of `dirs`.
pub fn conf_files_list_dropins<T: AsRef<str>>(
    dropin_dirname: &str,
    _root: Option<&str>,
    root_fd: BorrowedFd,
    flags: ConfFilesFlags,
    dirs: &[T],
) -> Result<Vec<String>> {
    let dropin_dirs: Vec<String> = dirs
        .iter()
        .map(|d| format!("{}/{dropin_dirname}", d.as_ref()))
        .collect();
    conf_files_list_strv_at(Some(".conf"), root_fd, flags, &dropin_dirs)
}

/// Gets the name of the file, the number of the line, the line, and a flag to set if the error it
/// returns only is about invalid configuration.
pub type ParseLine<'a> = dyn FnMut(&str, u32, &str, Option<&mut bool>) -> Result + 'a;

/// Feeds the lines of a flat configuration file to `parse_line`. The file is standard input for "-",
/// else it is searched in `config_dirs` unless it is a path. Returns the first error, or whether the
/// file was there; `invalid_config` is set if lines were skipped as invalid.
pub fn conf_file_read(
    root: Option<&str>,
    config_dirs: &[String],
    name: &str,
    parse_line: &mut ParseLine<'_>,
    ignore_enoent: bool,
    mut invalid_config: Option<&mut bool>,
) -> Result<bool> {
    let mut name = name.to_owned();
    let mut stdin = std::io::stdin().lock();
    let mut buffered;
    let opened: Result<&mut dyn BufRead> = if name == "-" {
        name = "<stdin>".into();
        log_debug!("Reading config from stdin{}", glyph(Glyph::Ellipsis));
        Ok(&mut stdin)
    } else {
        let file = if is_path(&name) {
            name = path_make_absolute_cwd(&name)
                .map_err(|e| log_error_errno!(e, "Failed to make path absolute"))?;
            File::open(&name).map_err(|e| errno_of(&e))
        } else {
            search_and_fopen(&name, root, config_dirs).map(|(file, path)| {
                name = path;
                file
            })
        };
        match file {
            Ok(file) => {
                log_debug!("Reading config file \"{name}\"{}", glyph(Glyph::Ellipsis));
                buffered = BufReader::new(file);
                Ok(&mut buffered)
            }
            Err(e) => Err(e),
        }
    };
    let f = match opened {
        Err(e @ Errno::ENOENT) if ignore_enoent => {
            log_debug_errno!(e, "Failed to open \"{name}\", ignoring");
            return Ok(false);
        }
        r => r.map_err(|e| log_error_errno!(e, "Failed to read '{name}'"))?,
    };

    let mut r = Ok(true);
    let mut v = 0;
    loop {
        let line = read_stripped_line(f, LONG_LINE_MAX);
        let Some(line) = line.map_err(|e| log_error_errno!(e, "Failed to read '{name}'"))? else {
            break;
        };
        v += 1;
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut invalid_line = false;
        let k = parse_line(
            &name,
            v,
            &line,
            invalid_config.is_some().then_some(&mut invalid_line),
        );
        match (&mut invalid_config, k) {
            (_, Ok(())) => {}
            (Some(invalid_config), Err(_)) if invalid_line => **invalid_config = true,
            (_, Err(e)) => r = r.and(Err(e)),
        }
    }
    r
}

#[cfg(test)]
#[path = "tests/conf_files.rs"]
mod tests;
