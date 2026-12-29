//! `CopyFiles=` and its relatives: filling a new file system with files.

use super::types::*;
use crate::arguments::arg;
use nix::fcntl::{OFlag, openat};
use nix::mount::MsFlags;
use nix::sys::stat::{Mode, UtimensatFlags, fstat, stat, utimensat};
use nix::sys::time::{TimeSpec, TimeValLike};
use nix::unistd::{getgid, getuid, symlinkat};
use sd_basic::btrfs_util::{
    BtrfsSubvolFlags, btrfs_subvol_make_default, btrfs_subvol_set_read_only,
};
use sd_basic::chase::{ChaseFlags, chase, chase_and_open, chase_and_open_parent, chase_and_stat};
use sd_basic::copy::{
    CopyFlags, CopyTreeOptions, DenyType, copy_access, copy_bytes, copy_times_full,
    copy_tree_at_full, copy_xattr,
};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fs_util::{futimens_opath, var_tmp_dir};
use sd_basic::gpt::{PartitionDesignator, partition_mountpoints};
use sd_basic::log::LOG_ERR;
use sd_basic::mkdir::{mkdir_p, mkdir_p_root_full};
use sd_basic::mount_util::mount_nofollow_verbose;
use sd_basic::mountpoint_util::fstype_can_ownership;
use sd_basic::path_util::{
    empty_or_root, path_equal, path_extract_directory, path_extract_filename_full, path_join,
    path_startswith,
};
use sd_basic::process_util::{ForkFlags, ForkResult, pidref_safe_fork};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::stat_util::{InodeKey, fd_verify_regular, stat_inode_same};
use sd_basic::sync_util::syncfs_path;
use sd_basic::time::{USEC_INFINITY, Usec};
use sd_basic::tmpfile_util::tempfn_random_child;
use sd_basic::xattr_util::xsetxattr_strv;
use sd_basic::{
    Errno, Result, log_debug, log_error_errno, log_error_errno_field, log_info, log_notice_errno,
};
use sd_shared::install_file::parse_source_date_epoch;
use sd_shared::log_error_synthetic;
use std::collections::HashMap;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

type Denylist = HashMap<InodeKey, DenyType>;
type SubvolumesByInode = HashMap<InodeKey, BtrfsSubvolFlags>;
type SubvolumesByPath = HashMap<String, BtrfsSubvolFlags>;

const UID_INVALID: libc::uid_t = libc::uid_t::MAX;
const GID_INVALID: libc::gid_t = libc::gid_t::MAX;

/// `--copy-source=`
fn copy_source() -> Option<&'static str> {
    arg().copy_source.as_deref()
}

fn source_name() -> &'static str {
    copy_source().unwrap_or_default()
}

/// A directory tree that is removed at the end.
pub struct TemporaryTree(pub String);

impl Drop for TemporaryTree {
    fn drop(&mut self) {
        let _ = rm_rf(&self.0, RemoveFlags::ROOT | RemoveFlags::PHYSICAL);
    }
}

/// The inode in the source, `None` if there is no such file.
fn stat_source(path: &str) -> Result<Option<InodeKey>> {
    match chase_and_stat(path, copy_source(), ChaseFlags::PREFIX_ROOT) {
        Ok(st) => Ok(Some(InodeKey::from(&st))),
        Err(Errno::ENOENT) => Ok(None),
        Err(e) => Err(log_error_errno!(
            e,
            "Failed to stat source file '{}/{path}'",
            source_name()
        )),
    }
}

/// What is listed first counts.
fn add_exclude_path(path: &str, denylist: &mut Denylist, type_: DenyType) -> Result {
    if let Some(inode) = stat_source(path)? {
        denylist.entry(inode).or_insert(type_);
    }
    Ok(())
}

fn deny_type(path: &str) -> DenyType {
    if path.ends_with('/') {
        DenyType::Contents
    } else {
        DenyType::Inode
    }
}

/// Everything of the first list, and what the second one adds to it.
fn shallow_join<'a>(a: &'a [String], b: &'a [String]) -> Vec<&'a str> {
    let mut joined: Vec<&str> = a.iter().map(String::as_str).collect();
    for s in b {
        if !joined.contains(&s.as_str()) {
            joined.push(s);
        }
    }
    joined
}

fn file_is_denylisted(source: &str, denylist: &Denylist) -> Result<bool> {
    let st = chase_and_stat(source, copy_source(), ChaseFlags::PREFIX_ROOT).map_err(|e| {
        log_error_errno!(e, "Failed to stat source file '{}/{source}'", source_name())
    })?;
    if denylist.get(&InodeKey::from(&st)) == Some(&DenyType::Inode) {
        return Ok(true);
    }

    let root = copy_source().filter(|s| !s.is_empty()).unwrap_or("/");
    let rst = stat(root).map_err(|e| log_error_errno!(e, "Failed to stat '{root}'"))?;
    let (_, mut pfd) = chase_and_open_parent(source, copy_source(), ChaseFlags::PREFIX_ROOT)
        .map_err(|e| log_error_errno!(e, "Failed to chase '{}/{source}'", source_name()))?;
    loop {
        let st = fstat(&pfd).map_err(|e| log_error_errno!(e, "Failed to stat parent"))?;
        if denylist.contains_key(&InodeKey::from(&st)) {
            return Ok(true);
        }
        if stat_inode_same(&st, &rst) {
            return Ok(false);
        }
        let flags = OFlag::O_DIRECTORY | OFlag::O_RDONLY | OFlag::O_CLOEXEC;
        pfd = openat(&pfd, "..", flags, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Failed to open parent directory"))?;
    }
}

fn timespec(ts: Usec) -> libc::timespec {
    *TimeSpec::microseconds(ts as i64).as_ref()
}

/// Adding an entry to a directory bumps its mtime. This clamps it back.
fn clamp_directory_mtime(dir_fd: BorrowedFd, ts: Usec) -> Result {
    if ts == USEC_INFINITY {
        return Ok(());
    }
    let omit = libc::timespec {
        tv_sec: 0,
        tv_nsec: libc::UTIME_OMIT,
    };
    // chase() hands out O_PATH descriptors.
    futimens_opath(dir_fd, Some(&[omit, timespec(ts)]))
}

fn open_directory(path: &str, root: &str) -> Result<OwnedFd> {
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    chase_and_open(path, Some(root), ChaseFlags::PREFIX_ROOT, flags)
}

fn set_validatefs_xattr(fd: BorrowedFd, name: &str, l: &[String]) -> Result {
    if l.is_empty() {
        return Ok(());
    }
    let name = format!("user.validatefs.{name}");
    xsetxattr_strv(fd, "", libc::AT_EMPTY_PATH, &name, l)
        .map_err(|e| log_error_errno!(e, "Failed to set '{name}' extended attribute"))
}

impl Context {
    /// `make_copy_files_denylist()`. `None` if all of the source is excluded.
    fn make_copy_files_denylist(
        &self,
        p: &Partition,
        source: &str,
        target: &str,
    ) -> Result<Option<Denylist>> {
        let mut denylist = Denylist::new();

        // Almost certainly not intended to end up in an image
        for s in APIVFS_TMP_DIRS {
            add_exclude_path(s, &mut denylist, DenyType::Contents)?;
        }

        let none: &[String] = &[];
        let (more_source, more_target) = self.supplement_of(p).map_or((none, none), |s| {
            (&s.exclude_files_source, &s.exclude_files_target)
        });
        for e in shallow_join(&p.exclude_files_source, more_source) {
            if path_startswith(source, e).is_some() {
                return Ok(None);
            }
            add_exclude_path(e, &mut denylist, deny_type(e))?;
        }
        for e in shallow_join(&p.exclude_files_target, more_target) {
            if path_startswith(target, e).is_some() {
                return Ok(None);
            }
            if let Some(s) = path_startswith(e, target) {
                add_exclude_path(&path_join(&[source, s]), &mut denylist, deny_type(e))?;
            }
        }

        // With "CopyFiles=/abc:/" what is in /abc/proc would end up in the top level proc directory of
        // the root partition. Hence for such lines everything named like an API file system or the
        // mount point of another partition of the image is excluded, but not the directory itself.
        let is_root = |p: &Partition| p.type_.designator == Some(PartitionDesignator::Root);
        if is_root(p) && empty_or_root(Some(target)) {
            let mountpoints = self
                .iter()
                .filter(|q| !is_root(q))
                .filter_map(|q| q.type_.designator)
                .flat_map(partition_mountpoints)
                .copied();
            for s in mountpoints.chain(APIVFS_TMP_DIRS) {
                add_exclude_path(&path_join(&[source, s]), &mut denylist, DenyType::Contents)?;
            }
        }
        Ok(Some(denylist))
    }

    /// The subvolumes of the partition and of its supplement, whose flags don't override.
    fn subvolumes<'a>(
        &'a self,
        p: &'a Partition,
    ) -> impl Iterator<Item = (&'a String, BtrfsSubvolFlags)> {
        p.subvolumes
            .iter()
            .chain(
                self.supplement_of(p)
                    .into_iter()
                    .flat_map(|s| &s.subvolumes),
            )
            .map(|(path, flags)| (path, *flags))
    }

    fn make_subvolumes_hashmap(&self, p: &Partition) -> SubvolumesByPath {
        let mut subvolumes = SubvolumesByPath::new();
        for (path, flags) in self.subvolumes(p) {
            subvolumes.entry(path.clone()).or_insert(flags);
        }
        subvolumes
    }

    fn make_subvolumes_by_source_inode_hashmap(
        &self,
        p: &Partition,
        source: &str,
        target: &str,
    ) -> Result<SubvolumesByInode> {
        let mut subvolumes = SubvolumesByInode::new();
        for (path, flags) in self.subvolumes(p) {
            if let Some(s) = path_startswith(path, target)
                && let Some(inode) = stat_source(&path_join(&[source, s]))?
            {
                subvolumes.entry(inode).or_insert(flags);
            }
        }
        Ok(subvolumes)
    }

    fn do_copy_files(&self, p: &Partition, root: &str) -> Result {
        let subvolumes = self.make_subvolumes_hashmap(p);
        let copy_files: Vec<_> = p
            .copy_files
            .iter()
            .chain(
                self.supplement_of(p)
                    .into_iter()
                    .flat_map(|s| &s.copy_files),
            )
            .collect();
        let copy_ownership = p.format.as_deref().is_some_and(fstype_can_ownership);
        let ts = parse_source_date_epoch();

        // copy_tree_at() copies the permissions of directories that it creates. But we created the
        // root directory, so it gets those of the first source directory that targets "/".
        for line in &copy_files {
            if !path_equal(&line.target, "/") {
                continue;
            }
            let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
            let rfd = nix::fcntl::open(root, flags, Mode::empty())?;
            let flags = OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOCTTY;
            let sfd =
                match chase_and_open(&line.source, copy_source(), ChaseFlags::PREFIX_ROOT, flags) {
                    Ok(fd) => fd,
                    Err(Errno::ENOTDIR) => continue,
                    Err(e) => {
                        return Err(log_error_errno!(
                            e,
                            "Failed to open source file '{}{}'",
                            source_name(),
                            line.source
                        ));
                    }
                };
            let _ = copy_xattr(sfd.as_fd(), "", rfd.as_fd(), "", CopyFlags::ALL_XATTRS);
            if copy_ownership {
                let _ = copy_access(sfd.as_fd(), rfd.as_fd());
            }
            let _ = copy_times_full(sfd.as_fd(), rfd.as_fd(), CopyFlags::empty(), ts);
            break;
        }

        for line in copy_files {
            self.copy_files_line(p, root, line, &subvolumes, copy_ownership, ts)?;
        }
        Ok(())
    }

    fn copy_files_line(
        &self,
        p: &Partition,
        root: &str,
        line: &CopyFiles,
        subvolumes: &SubvolumesByPath,
        copy_ownership: bool,
        ts: Usec,
    ) -> Result {
        let (source, target) = (line.source.as_str(), line.target.as_str());
        let Some(denylist) = self.make_copy_files_denylist(p, source, target)? else {
            return Ok(());
        };
        let subvolumes_by_source_inode =
            self.make_subvolumes_by_source_inode_hashmap(p, source, target)?;

        let sfd = match chase_and_open(
            source,
            copy_source(),
            ChaseFlags::PREFIX_ROOT,
            OFlag::O_CLOEXEC | OFlag::O_NOCTTY,
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => {
                log_notice_errno!(
                    Errno::ENOENT,
                    "Failed to open source file '{}{source}', skipping",
                    source_name()
                );
                return Ok(());
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to open source file '{}{source}'",
                    source_name()
                ));
            }
        };

        let is_directory = match fd_verify_regular(sfd.as_fd()) {
            Ok(()) => false,
            Err(Errno::EISDIR) => true,
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to check type of source file '{source}'"
                ));
            }
        };

        // Creates the parent directory of the target, and opens it.
        let open_parent = || -> Result<(OwnedFd, String)> {
            let dn = path_extract_directory(target)
                .map_err(|e| log_error_errno!(e, "Failed to extract directory from '{target}'"))?;
            mkdir_p_root_full(
                Some(root),
                &dn,
                UID_INVALID,
                GID_INVALID,
                0o755,
                ts,
                Some(subvolumes),
            )
            .map_err(|e| log_error_errno!(e, "Failed to create parent directory '{dn}'"))?;
            let pfd = open_directory(&dn, root)
                .map_err(|e| log_error_errno!(e, "Failed to open parent directory of target"))?;
            Ok((pfd, dn))
        };
        let clamp = |pfd: &OwnedFd, dn: &str| {
            clamp_directory_mtime(pfd.as_fd(), ts)
                .map_err(|e| log_error_errno!(e, "Failed to set timestamp of '{dn}'"))
        };

        if is_directory {
            let mut options = CopyTreeOptions {
                override_uid: (!copy_ownership).then(|| getuid().as_raw()),
                override_gid: (!copy_ownership).then(|| getgid().as_raw()),
                flags: line.flags,
                ts_clamp: (ts != USEC_INFINITY).then_some(ts),
                denylist: Some(&denylist),
                subvolumes: Some(&subvolumes_by_source_inode),
                progress_path: None,
                progress_bytes: None,
            };
            let failed = |e| {
                log_error_errno!(
                    e,
                    "Failed to copy '{}{source}' to '{root}{target}'",
                    source_name()
                )
            };
            match open_directory(target, root) {
                Ok(tfd) => {
                    copy_tree_at_full(sfd.as_fd(), ".", tfd.as_fd(), ".", &mut options)
                        .map_err(failed)?;
                }
                Err(Errno::ENOENT) => {
                    let (name, _) = path_extract_filename_full(target).map_err(|e| {
                        log_error_errno!(e, "Failed to extract filename from '{target}'")
                    })?;
                    let (pfd, dn) = open_parent()?;
                    copy_tree_at_full(sfd.as_fd(), ".", pfd.as_fd(), &name, &mut options)
                        .map_err(failed)?;
                    clamp(&pfd, &dn)?;
                }
                Err(e) => {
                    return Err(log_error_errno!(
                        e,
                        "Failed to open target directory '{target}'"
                    ));
                }
            }
            return Ok(());
        }

        if file_is_denylisted(source, &denylist)? {
            log_debug!("{source} is in the denylist, ignoring");
            return Ok(());
        }
        let name = match path_extract_filename_full(target) {
            Ok((name, false)) => name,
            Ok((_, true)) | Err(Errno::EADDRNOTAVAIL) => {
                return Err(log_error_synthetic!(
                    Errno::EISDIR,
                    "Target path '{target}' refers to a directory, but source path '{source}' refers to regular file, can't copy."
                ));
            }
            Err(e) => {
                return Err(log_error_errno!(
                    e,
                    "Failed to extract filename from '{target}'"
                ));
            }
        };
        let (pfd, dn) = open_parent()?;
        let flags = OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_WRONLY | OFlag::O_CLOEXEC;
        let tfd = openat(&pfd, name.as_str(), flags, Mode::S_IRWXU)
            .map_err(|e| log_error_errno!(e, "Failed to create target file '{target}'"))?;
        copy_bytes(
            sfd.as_fd(),
            tfd.as_fd(),
            u64::MAX,
            CopyFlags::HOLES | CopyFlags::SIGINT | CopyFlags::TRUNCATE,
        )
        .map_err(|e| {
            log_error_errno!(
                e,
                "Failed to copy '{source}' to '{}{target}'",
                source_name()
            )
        })?;
        let _ = copy_xattr(sfd.as_fd(), "", tfd.as_fd(), "", CopyFlags::ALL_XATTRS);
        if copy_ownership {
            let _ = copy_access(sfd.as_fd(), tfd.as_fd());
        }
        let _ = copy_times_full(sfd.as_fd(), tfd.as_fd(), CopyFlags::empty(), ts);
        clamp(&pfd, &dn)
    }

    fn do_make_directories(&self, p: &Partition, root: &str) -> Result {
        let subvolumes = self.make_subvolumes_hashmap(p);
        let none: &[String] = &[];
        let more = self.supplement_of(p).map_or(none, |s| &s.make_directories);
        for d in shallow_join(&p.make_directories, more) {
            mkdir_p_root_full(
                Some(root),
                d,
                UID_INVALID,
                GID_INVALID,
                0o755,
                parse_source_date_epoch(),
                Some(&subvolumes),
            )
            .map_err(|e| log_error_errno!(e, "Failed to create directory '{d}' in file system"))?;
        }
        Ok(())
    }

    fn make_subvolumes_read_only(&self, p: &Partition, root: &str) -> Result {
        let all = p.subvolumes.iter().chain(
            self.supplement_of(p)
                .into_iter()
                .flat_map(|s| &s.subvolumes),
        );
        for (path, _) in all.filter(|(_, flags)| flags.contains(BtrfsSubvolFlags::RO)) {
            btrfs_subvol_set_read_only(&path_join(&[root, path]), true)
                .map_err(|e| log_error_errno!(e, "Failed to make subvolume '{path}' read-only"))?;
        }
        Ok(())
    }

    fn siblings<'a>(&'a self, p: &'a Partition) -> impl Iterator<Item = &'a Partition> {
        p.siblings.iter().flatten().map(|&s| &self.partitions[s])
    }

    /// What systemd-validatefs@.service checks. The lists are sorted to be reproducible.
    fn do_make_validatefs_xattrs(&self, p: &Partition, root: &str) -> Result {
        if !p.adds_validatefs() {
            return Ok(());
        }
        let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        let fd = nix::fcntl::open(root, flags, Mode::empty())
            .map_err(|e| log_error_errno!(e, "Failed to open root inode '{root}'"))?;
        let unique = |l: Vec<String>| {
            let mut l = l;
            l.sort();
            l.dedup();
            l
        };

        let labels = std::iter::once(p)
            .chain(self.siblings(p))
            .filter_map(|s| s.new_label.clone())
            .collect();
        set_validatefs_xattr(fd.as_fd(), "gpt_label", &unique(labels))?;

        let uuids = std::iter::once(p)
            .chain(self.siblings(p))
            .map(|s| s.type_.uuid.to_uuid_string())
            .collect();
        set_validatefs_xattr(fd.as_fd(), "gpt_type_uuid", &unique(uuids))?;

        // Prefer the data from MountPoint= over what follows from the partition type.
        let mount_points: Vec<String> = if p.mountpoints.is_empty() {
            p.type_
                .designator
                .map_or(&[][..], partition_mountpoints)
                .iter()
                .map(|&m| m.to_owned())
                .collect()
        } else {
            p.mountpoints.iter().map(|m| m.where_.clone()).collect()
        };
        set_validatefs_xattr(fd.as_fd(), "mount_point", &mount_points)
    }

    fn populate(&self, p: &Partition, root: &str) -> Result {
        self.do_copy_files(p, root)?;
        self.do_make_directories(p, root)?;
        do_make_symlinks(p, root)?;
        self.do_make_validatefs_xattrs(p, root)
    }

    /// Prepares the files in a temporary directory, for file systems whose mkfs takes them from there.
    pub fn partition_populate_directory(&self, id: PartitionId) -> Result<TemporaryTree> {
        let p = &self.partitions[id];
        log_info!("Preparing to populate {} filesystem.", p.format());

        let vt = var_tmp_dir()
            .map_err(|e| log_error_errno!(e, "Could not determine temporary directory"))?;
        let root = tempfn_random_child(Some(&vt), Some("repart"))
            .map_err(|e| log_error_errno!(e, "Failed to generate temporary directory"))?;
        nix::unistd::mkdir(root.as_str(), Mode::from_bits_truncate(0o755))
            .map_err(|e| log_error_errno!(e, "Failed to create temporary directory"))?;
        let root = TemporaryTree(root);

        // Nothing below touches its atime, so set that here.
        let ts = parse_source_date_epoch();
        if ts != USEC_INFINITY {
            let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW;
            let rfd = nix::fcntl::open(root.0.as_str(), flags, Mode::empty())
                .map_err(|e| log_error_errno!(e, "Failed to open temporary directory"))?;
            futimens_opath(rfd.as_fd(), Some(&[timespec(ts); 2])).map_err(|e| {
                log_error_errno!(e, "Failed to set timestamp of temporary directory")
            })?;
        }

        self.populate(p, &root.0)?;
        log_info!("Ready to populate {} filesystem.", p.format());
        Ok(root)
    }

    fn populate_mounted(&self, p: &Partition, node: &str) -> Result {
        const FS: &str = "/run/systemd/mount-root";
        mkdir_p(FS, 0o700).map_err(|e| log_error_errno!(e, "Failed to create mount point"))?;
        let flags =
            MsFlags::MS_NOATIME | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC | MsFlags::MS_NOSUID;
        mount_nofollow_verbose(LOG_ERR, Some(node), FS, p.format.as_deref(), flags, None)?;
        self.populate(p, FS)?;
        self.make_subvolumes_read_only(p, FS)?;
        if let Some(d) = &p.default_subvolume {
            btrfs_subvol_make_default(&path_join(&[FS, d]))
                .map_err(|e| log_error_errno!(e, "Failed to make '{d}' the default subvolume"))?;
        }
        syncfs_path(AT_FDCWD, FS)
            .map_err(|e| log_error_errno!(e, "Failed to synchronize written files"))
    }

    /// Mounts the new file system and copies the files into it. This is done in a child process with a
    /// mount namespace of its own, so that nobody else sees the file system.
    pub fn partition_populate_filesystem(&self, id: PartitionId, node: &str) -> Result {
        let p = &self.partitions[id];
        log_info!("Populating {} filesystem.", p.format());

        let flags = ForkFlags::DEATHSIG_SIGTERM
            | ForkFlags::LOG
            | ForkFlags::WAIT
            | ForkFlags::NEW_MOUNTNS
            | ForkFlags::MOUNTNS_SLAVE;
        if let ForkResult::Child(_) = pidref_safe_fork("(sd-copy)", flags)? {
            let status = if self.populate_mounted(p, node).is_ok() {
                libc::EXIT_SUCCESS
            } else {
                libc::EXIT_FAILURE
            };
            // SAFETY: ends the child without running what the parent has registered for its own exit.
            unsafe { libc::_exit(status) }
        }

        log_info!("Successfully populated {} filesystem.", p.format());
        Ok(())
    }
}

/// The last step, hence nothing changes the timestamps of the links' directories again.
fn do_make_symlinks(p: &Partition, root: &str) -> Result {
    let ts = parse_source_date_epoch();
    for (path, target) in &p.make_symlinks {
        let flags = ChaseFlags::PREFIX_ROOT | ChaseFlags::PARENT | ChaseFlags::EXTRACT_FILENAME;
        let c = chase(path, Some(root), flags)
            .map_err(|e| log_error_errno_field!(e, "Failed to resolve {path} in {root}"))?;
        let name = c.path;
        let parent_fd =
            c.fd.ok_or(Errno::ENOENT)
                .map_err(|e| log_error_errno_field!(e, "Failed to resolve {path} in {root}"))?;
        symlinkat(target.as_str(), &parent_fd, name.as_str())
            .map_err(|e| log_error_errno!(e, "Failed to create symlink at {path} to {target}"))?;
        if ts != USEC_INFINITY {
            let t = TimeSpec::microseconds(ts as i64);
            utimensat(
                &parent_fd,
                name.as_str(),
                &t,
                &t,
                UtimensatFlags::NoFollowSymlink,
            )
            .map_err(|e| log_error_errno!(e, "Failed to set timestamp of symlink '{path}'"))?;
        }
        clamp_directory_mtime(parent_fd.as_fd(), ts)
            .map_err(|e| log_error_errno!(e, "Failed to set timestamp of '{path}'"))?;
    }
    Ok(())
}
