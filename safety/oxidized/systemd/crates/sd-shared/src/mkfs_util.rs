//! Calling the `mkfs` tools. `src/shared/mkfs-util.c`

use std::ffi::{CString, OsString};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::FileTypeExt;

use bitflags::bitflags;
use nix::mount::MsFlags;
use sd_basic::env_util::{getenv, secure_getenv};
use sd_basic::escape::{ShellEscapeFlags, quote_command_line};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::id128::Id128;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, log_enabled};
use sd_basic::memory_util::page_size;
use sd_basic::mount_util::mount_nofollow_verbose;
use sd_basic::mountpoint_util::fstype_is_ro;
use sd_basic::path_util::{filename_is_valid, find_executable, path_join};
use sd_basic::process_util::{
    ForkFlags, ForkResult, exec_path, pidref_safe_fork, pidref_safe_fork_full,
};
use sd_basic::recurse_dir::{RecurseDirFlags, readdir_all_at};
use sd_basic::stat_util::dir_is_empty;
use sd_basic::string_util::{char_is_cc, one_zero};
use sd_basic::strv::strv_split;
use sd_basic::time::{USEC_INFINITY, USEC_PER_SEC};
use sd_basic::utf8::{utf8_encoded_valid_unichar, utf8_to_ascii};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_full_errno, log_info,
    log_warning,
};

use crate::install_file::parse_source_date_epoch;
use crate::log_error_synthetic;

bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct MakeFileSystemFlags: u32 {
        /// Suppress the output of the command.
        const QUIET = 1 << 0;
        /// Enable discard on the file system.
        const DISCARD = 1 << 1;
        /// Enable fs-verity on the file system.
        const FS_VERITY = 1 << 2;
    }
}

pub fn mkfs_exists(fstype: &str) -> Result<bool> {
    // These are no real file system types.
    if matches!(fstype, "auto" | "swap") {
        return Err(Errno::EINVAL);
    }
    let mkfs = format!("mkfs.{fstype}");
    if !filename_is_valid(&mkfs) {
        return Err(Errno::EINVAL);
    }
    match find_executable(&mkfs) {
        Ok(_) => Ok(true),
        Err(Errno::ENOENT) => Ok(false),
        Err(e) => Err(e),
    }
}

/// The program that makes `fstype`. `have_root` says whether there is a source tree, `None` that this is not
/// known yet.
pub fn mkfs_find_or_warn(fstype: &str, have_root: Option<bool>) -> Result<String> {
    if fstype_is_ro(fstype) && have_root == Some(false) {
        return Err(log_error_synthetic!(
            Errno::EINVAL,
            "Cannot generate read-only filesystem {fstype} without a source tree."
        ));
    }

    let bin = match fstype {
        "swap" if have_root == Some(true) => {
            return Err(log_error_synthetic!(
                Errno::EINVAL,
                "A swap filesystem can't be populated, refusing"
            ));
        }
        "swap" => Some("mkswap"),
        "squashfs" => Some("mksquashfs"),
        "erofs" => Some("mkfs.erofs"),
        _ if fstype_is_ro(fstype) => {
            return Err(log_error_synthetic!(
                Errno::EOPNOTSUPP,
                "Don't know how to create read-only file system '{fstype}', refusing."
            ));
        }
        _ => None,
    };
    if let Some(bin) = bin {
        return match find_executable(bin) {
            Err(Errno::ENOENT) => Err(log_error_synthetic!(
                Errno::EPROTONOSUPPORT,
                "{bin} binary not available."
            )),
            r => r.map_err(|e| {
                log_error_errno!(e, "Failed to determine whether {bin} binary exists")
            }),
        };
    }

    if have_root == Some(true) && !mkfs_supports_root_option(fstype) {
        return Err(log_error_synthetic!(
            Errno::EOPNOTSUPP,
            "Populating with source tree is not supported for {fstype}"
        ));
    }
    let exists = mkfs_exists(fstype).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to determine whether mkfs binary for {fstype} exists"
        )
    })?;
    if !exists {
        return Err(log_error_synthetic!(
            Errno::EPROTONOSUPPORT,
            "mkfs binary for {fstype} not available."
        ));
    }
    Ok(format!("mkfs.{fstype}"))
}

pub fn mkfs_supports_root_option(fstype: &str) -> bool {
    fstype_is_ro(fstype) || matches!(fstype, "ext2" | "ext3" | "ext4" | "btrfs" | "vfat" | "xfs")
}

/// Not more than `max_len` bytes, and no cut characters.
fn mangle_linux_fs_label(s: &str, max_len: usize) -> Result<String> {
    let mut n = 0;
    while n < s.len() {
        let l = utf8_encoded_valid_unichar(&s.as_bytes()[n..])?;
        if n + l > max_len {
            break;
        }
        n += l;
    }
    Ok(s[..n].to_owned())
}

/// Classic FAT has 11 upper case characters, and `mkfs.vfat` refuses some of them.
fn mangle_fat_label(s: &str) -> Result<String> {
    let mut q = utf8_to_ascii(s, '_')?;
    q.truncate(11);
    q.make_ascii_uppercase();
    let refused = |c: char| "*?.,;:/\\|+=<>[]\"".contains(c) || char_is_cc(c as u8);
    Ok(q.replace(refused, "_"))
}

/// `$SOURCE_DATE_EPOCH` in seconds as *we* read it. The tools we call parse the variable themselves, so
/// without this they would act on values that we reject or read differently.
fn source_date_epoch_seconds() -> Option<String> {
    match parse_source_date_epoch() {
        USEC_INFINITY => None,
        epoch => Some((epoch / USEC_PER_SEC).to_string()),
    }
}

fn exit_failure() -> ! {
    // SAFETY: a forked child must not run the exit handlers of its parent.
    unsafe { libc::_exit(libc::EXIT_FAILURE) }
}

fn mtools_exec(argv: &[String], extra_fork_flags: ForkFlags) -> Result {
    if log_enabled(LOG_DEBUG) {
        log_debug!(
            "Invoking mtools command: {}",
            quote_command_line(argv, ShellEscapeFlags::EMPTY)
        );
    }
    // mkfs.vfat and mtools expect different things of a file system, so the stricter checks are off. The rest makes
    // the timestamps reproducible.
    let mut env = vec!["MTOOLS_SKIP_CHECK=1".to_owned(), "TZ=UTC".to_owned()];
    env.extend(source_date_epoch_seconds().map(|s| format!("SOURCE_DATE_EPOCH={s}")));
    let flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::WAIT
        | ForkFlags::STDOUT_TO_STDERR
        | ForkFlags::CLOSE_ALL_FDS
        | extra_fork_flags;
    if let ForkResult::Child(_) = pidref_safe_fork("(mtools)", flags)? {
        let e = exec_path(&argv[0], argv, &env);
        let level = if extra_fork_flags.contains(ForkFlags::LOG) {
            LOG_ERR
        } else {
            LOG_DEBUG
        };
        log_full_errno!(level, e, "Failed to execute {}", argv[0]);
        exit_failure();
    }
    Ok(())
}

fn mcopy_flush_files(
    mcopy_bin: &str,
    node: &str,
    dest_rel: &str,
    file_batch: &mut Vec<String>,
) -> Result {
    let batch = std::mem::take(file_batch);
    if batch.is_empty() {
        return Ok(());
    }
    let mut argv: Vec<String> = [mcopy_bin, "-p", "-Q", "-m", "-i", node]
        .map(String::from)
        .into();
    argv.extend(batch);
    // Without the slash a single file would be renamed to that path.
    argv.push(format!("::{dest_rel}/"));
    mtools_exec(&argv, ForkFlags::LOG)
}

/// `mcopy -s` goes through the source in the order of the host's file system. So that the entries always come
/// in the same order, we do the recursion ourselves, and call the tools for one directory after the other.
fn do_mcopy_recurse(
    mcopy_bin: &str,
    mmd_bin: &str,
    node: &str,
    src_root: &str,
    dest_rel: &str,
) -> Result {
    let entries = readdir_all_at(
        AT_FDCWD,
        src_root,
        RecurseDirFlags::SORT | RecurseDirFlags::ENSURE_TYPE,
    )
    .map_err(|e| log_error_errno!(e, "Failed to read '{src_root}' contents"))?;
    let mut file_batch = Vec::new();
    for ent in entries {
        let Ok(name) = ent.name.to_str() else {
            return Err(log_error_errno!(
                Errno::EILSEQ,
                "Failed to read '{src_root}' contents"
            ));
        };
        if !matches!(ent.kind, libc::DT_REG | libc::DT_DIR) {
            log_debug!(
                "{src_root}/{name} is not a file/directory which are the only file types supported by vfat, ignoring"
            );
            continue;
        }
        let src = path_join(&[src_root, name]);
        if ent.kind == libc::DT_REG {
            file_batch.push(src);
            continue;
        }

        // The files before it first, for the order of the entries in the parent directory.
        mcopy_flush_files(mcopy_bin, node, dest_rel, &mut file_batch)?;
        let child_rel = format!("{dest_rel}/{name}");
        let argv = [mmd_bin, "-Ds", "-DS", "-i", node, &format!("::{child_rel}")].map(String::from);
        // With -Ds and -DS mmd skips a directory that exists already, but fails in the end nevertheless. If
        // anything else went wrong, filling the directory will fail.
        if let Err(e) = mtools_exec(&argv, ForkFlags::empty()) {
            log_debug_errno!(
                e,
                "mtools mmd operation failed, assuming because directory already existed, ignoring"
            );
        }
        do_mcopy_recurse(mcopy_bin, mmd_bin, node, &src, &child_rel)?;
    }
    mcopy_flush_files(mcopy_bin, node, dest_rel, &mut file_batch)
}

fn do_mcopy(node: &str, root: &str) -> Result {
    if !matches!(dir_is_empty(root, false), Ok(false)) {
        return Ok(());
    }
    let find = |bin: &str| match find_executable(bin) {
        Err(Errno::ENOENT) => Err(log_error_synthetic!(
            Errno::EPROTONOSUPPORT,
            "Could not find {bin} binary."
        )),
        r => r.map_err(|e| log_error_errno!(e, "Failed to determine whether {bin} binary exists")),
    };
    let mcopy = find("mcopy")?;
    let mmd = find("mmd")?;
    do_mcopy_recurse(&mcopy, &mmd, node, root, "")
}

/// Our environment, changed as the tool needs it, and with our reading of `$SOURCE_DATE_EPOCH` or none.
fn mkfs_environment(changes: &[(&str, String)], source_date_epoch: Option<String>) -> Vec<CString> {
    let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| k != "SOURCE_DATE_EPOCH" && !changes.iter().any(|(c, _)| k == c))
        .collect();
    env.extend(
        changes
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v))),
    );
    env.extend(source_date_epoch.map(|s| (OsString::from("SOURCE_DATE_EPOCH"), OsString::from(s))));
    env.into_iter()
        .filter_map(|(mut k, v)| {
            k.push("=");
            k.push(v);
            CString::new(k.into_vec()).ok()
        })
        .collect()
}

/// `execvp()` with another environment. Only returns on failure.
fn execvpe(file: &str, argv: &[String], env: &[CString]) -> Errno {
    let argv: std::result::Result<Vec<CString>, _> =
        argv.iter().map(|s| CString::new(s.as_str())).collect();
    let (Ok(file), Ok(argv)) = (CString::new(file), argv) else {
        return Errno::EINVAL;
    };
    match nix::unistd::execvpe(&file, &argv, env) {
        Err(e) => e,
        Ok(never) => match never {},
    }
}

/// Formats `node`, and fills the file system with what is in `root`. A `sector_size` of 0 leaves the choice to
/// the tool.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "ten arguments and a section for each type of file system, as in C"
)]
pub fn make_filesystem(
    node: &str,
    fstype: &str,
    label: &str,
    root: Option<&str>,
    uuid: Id128,
    flags: MakeFileSystemFlags,
    sector_size: u64,
    compression: Option<&str>,
    compression_level: Option<&str>,
    extra_mkfs_args: &[String],
) -> Result {
    let quiet = flags.contains(MakeFileSystemFlags::QUIET);
    let discard = flags.contains(MakeFileSystemFlags::DISCARD);
    let mkfs = mkfs_find_or_warn(fstype, Some(root.is_some()))?;

    let mut vol_id = uuid.to_uuid_string();
    let label = match fstype {
        "ext2" | "ext3" | "ext4" | "xfs" | "swap" => {
            let max_len = match fstype {
                "xfs" => 12,
                "swap" => 15,
                _ => 16,
            };
            mangle_linux_fs_label(label, max_len).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to determine volume label from string \"{label}\""
                )
            })?
        }
        "vfat" => {
            vol_id = vol_id[..8].to_owned();
            mangle_fat_label(label).map_err(|e| {
                log_error_errno!(e, "Failed to determine FAT label from string \"{label}\"")
            })?
        }
        _ => label.to_owned(),
    };

    let mut argv = vec![mkfs.clone()];
    let mut env = Vec::new();
    let mut silence_stdout = false;
    // When changing this, also adjust the last messages below.
    match fstype {
        "ext2" | "ext3" | "ext4" => {
            // The seed is the UUID, to be reproducible.
            let ext_e_opts = format!(
                "{},lazy_itable_init=1,hash_seed={vol_id}",
                if discard { "discard" } else { "nodiscard" }
            );
            argv.extend(
                [
                    "-L",
                    &label,
                    "-U",
                    &vol_id,
                    "-I",
                    "256",
                    "-m",
                    "0",
                    "-E",
                    &ext_e_opts,
                    "-b",
                    "4096",
                    "-T",
                    "default",
                ]
                .map(String::from),
            );
            if let Some(root) = root {
                argv.extend(["-d", root].map(String::from));
            }
            if quiet {
                argv.push("-q".into());
            }
            if flags.contains(MakeFileSystemFlags::FS_VERITY) {
                argv.extend(["-O", "verity"].map(String::from));
            }
            argv.push(node.into());
            if sector_size > 0 {
                env.push(("MKE2FS_DEVICE_SECTSIZE", sector_size.to_string()));
            }
            // For e2fsprogs before 1.47.1, which does not know $SOURCE_DATE_EPOCH.
            if secure_getenv("E2FSPROGS_FAKE_TIME").is_none()
                && let Some(seconds) = source_date_epoch_seconds()
            {
                env.push(("E2FSPROGS_FAKE_TIME", seconds));
            }
        }
        "btrfs" => {
            argv.extend(["-L", &label, "-U", &vol_id].map(String::from));
            if !discard {
                argv.push("--nodiscard".into());
            }
            if let Some(root) = root {
                argv.extend(["-r", root].map(String::from));
            }
            if quiet {
                argv.push("-q".into());
            }
            if let Some(compression) = compression {
                if root.is_none() {
                    log_warning!(
                        "Btrfs compression setting ignored because no files are being copied. \
                         Compression= can only be applied when CopyFiles= is also specified."
                    );
                } else {
                    let level = compression_level
                        .map(|l| format!(":{l}"))
                        .unwrap_or_default();
                    argv.extend(["--compress".to_owned(), format!("{compression}{level}")]);
                }
            }
            // It warns about changes in 5.15 even with -q.
            silence_stdout = quiet;
            // It expects a sector size of at least 4k bytes.
            if sector_size > 0 {
                argv.push(format!("--sectorsize={}", sector_size.max(4 * 1024)));
            }
            argv.push(node.into());
        }
        "f2fs" => {
            // -g are the default options, and without -f it does not write to an empty partition.
            argv.extend(
                [
                    "-g",
                    "-f",
                    "-l",
                    &label,
                    "-U",
                    &vol_id,
                    "-t",
                    one_zero(discard),
                ]
                .map(String::from),
            );
            if quiet {
                argv.push("-q".into());
            }
            if flags.contains(MakeFileSystemFlags::FS_VERITY) {
                argv.extend(["-O", "verity"].map(String::from));
            }
            if sector_size > 0 {
                argv.extend(["-w".to_owned(), sector_size.to_string()]);
            }
            argv.push(node.into());
        }
        "xfs" => {
            argv.extend(
                [
                    "-L",
                    &label,
                    "-m",
                    &format!("uuid={vol_id}"),
                    "-m",
                    "reflink=1",
                ]
                .map(String::from),
            );
            if !discard {
                argv.push("-K".into());
            }
            if let Some(root) = root {
                argv.extend(["-p", root].map(String::from));
            }
            if sector_size > 0 {
                argv.extend(["-s".to_owned(), format!("size={sector_size}")]);
            }
            if quiet {
                argv.push("-q".into());
            }
            argv.push(node.into());
        }
        "vfat" => {
            // Yes, this forces FAT32.
            argv.extend(["-i", &vol_id, "-n", &label, "-F", "32"].map(String::from));
            if sector_size > 0 {
                argv.extend(["-S".to_owned(), sector_size.to_string()]);
            }
            argv.push(node.into());
            silence_stdout = quiet;
        }
        "swap" => {
            argv.extend(["-L", &label, "-U", &vol_id, node].map(String::from));
            silence_stdout = quiet;
        }
        "squashfs" => {
            // It expects the arguments before the options.
            argv.extend([root.unwrap_or_default(), node, "-noappend"].map(String::from));
            if let Some(compression) = compression {
                argv.extend(["-comp", compression].map(String::from));
                if let Some(level) = compression_level {
                    argv.extend(["-Xcompression-level", level].map(String::from));
                }
            }
            silence_stdout = quiet;
        }
        "erofs" => {
            argv.extend(["-U", &vol_id].map(String::from));
            if quiet {
                argv.push("--quiet".into());
            }
            if let Some(compression) = compression {
                let level = compression_level
                    .map(|l| format!(",level={l}"))
                    .unwrap_or_default();
                argv.push(format!("-z{compression}{level}"));
            }
            // The default is the page size, and larger ones are refused.
            if sector_size > 0 && sector_size < page_size() as u64 {
                argv.push(format!("-b{sector_size}"));
            }
            argv.extend([node, root.unwrap_or_default()].map(String::from));
        }
        _ => argv.push(node.into()),
    }
    argv.extend_from_slice(extra_mkfs_args);

    let mut fork_flags = ForkFlags::RESET_SIGNALS
        | ForkFlags::RLIMIT_NOFILE_SAFE
        | ForkFlags::DEATHSIG_SIGTERM
        | ForkFlags::LOG
        | ForkFlags::WAIT
        | ForkFlags::CLOSE_ALL_FDS
        | ForkFlags::REARRANGE_STDIO
        | ForkFlags::REOPEN_LOG;
    if fstype == "btrfs" {
        let st =
            std::fs::metadata(node).map_err(|e| log_error_errno!(e, "Failed to stat '{node}'"))?;
        if st.file_type().is_block_device() {
            fork_flags |= ForkFlags::NEW_MOUNTNS;
        }
    }

    let source_date_epoch = source_date_epoch_seconds();
    log_info!("Formatting {node} as {fstype}");
    if log_enabled(LOG_DEBUG) {
        log_debug!(
            "Executing mkfs command: {}",
            quote_command_line(&argv, ShellEscapeFlags::EMPTY)
        );
    }

    let stdout = if silence_stdout {
        -libc::EBADF
    } else {
        libc::STDERR_FILENO
    };
    let stdio_fds = [-libc::EBADF, stdout, libc::STDERR_FILENO];
    if let ForkResult::Child(_) =
        pidref_safe_fork_full("(mkfs)", Some(stdio_fds), &mut [], fork_flags)?
    {
        let env = mkfs_environment(&env, source_date_epoch);
        // mkfs.btrfs refuses block devices with mounted partitions, even if it only touches free space. So let
        // it think that nothing is mounted: https://github.com/kdave/btrfs-progs/issues/640
        if fork_flags.contains(ForkFlags::NEW_MOUNTNS) {
            let _ = mount_nofollow_verbose(
                LOG_DEBUG,
                Some("/dev/null"),
                "/proc/self/mounts",
                None,
                MsFlags::MS_BIND,
                None,
            );
        }
        let e = execvpe(&mkfs, &argv, &env);
        log_error_errno!(e, "Failed to execute {mkfs}");
        exit_failure();
    }

    if let ("vfat", Some(root)) = (fstype, root) {
        do_mcopy(node, root)?;
    }
    match fstype {
        "ext2" | "ext3" | "ext4" | "btrfs" | "f2fs" | "xfs" | "vfat" | "swap" => log_info!(
            "{node} successfully formatted as {fstype} (label \"{label}\", uuid {vol_id})"
        ),
        "erofs" => {
            log_info!("{node} successfully formatted as {fstype} (uuid {vol_id}, no label)");
        }
        _ => log_info!("{node} successfully formatted as {fstype} (no label or uuid specified)"),
    }
    Ok(())
}

/// `$SYSTEMD_COMPONENT_MKFS_OPTIONS_FSTYPE`
pub fn mkfs_options_from_env(component: &str, fstype: &str) -> Vec<String> {
    let name = format!("SYSTEMD_{component}_MKFS_OPTIONS_{fstype}").to_ascii_uppercase();
    getenv(&name)
        .map(|e| strv_split(&e, None))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels() {
        assert_eq!(
            mangle_linux_fs_label("root-x86-64", 16).unwrap(),
            "root-x86-64"
        );
        assert_eq!(mangle_linux_fs_label("root-x86-64", 4).unwrap(), "root");
        assert_eq!(mangle_linux_fs_label("aäö", 4).unwrap(), "aä");
        assert_eq!(
            mangle_fat_label("esp.ä of the system").unwrap(),
            "ESP__ OF TH"
        );
    }

    #[test]
    fn programs() {
        assert_eq!(mkfs_exists("auto"), Err(Errno::EINVAL));
        assert_eq!(mkfs_exists("swap"), Err(Errno::EINVAL));
        assert_eq!(mkfs_exists("a/b"), Err(Errno::EINVAL));
        assert_eq!(mkfs_exists("no-such-thing"), Ok(false));
        assert_eq!(mkfs_find_or_warn("erofs", Some(false)), Err(Errno::EINVAL));
        assert_eq!(mkfs_find_or_warn("swap", Some(true)), Err(Errno::EINVAL));
        assert_eq!(
            mkfs_find_or_warn("iso9660", Some(true)),
            Err(Errno::EOPNOTSUPP)
        );
        assert_eq!(
            mkfs_find_or_warn("f2fs", Some(true)),
            Err(Errno::EOPNOTSUPP)
        );
        assert_eq!(
            mkfs_find_or_warn("no-such-thing", None),
            Err(Errno::EPROTONOSUPPORT)
        );
    }
}
