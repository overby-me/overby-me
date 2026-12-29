//! `src/shared/tar-util.c`: archives of directory trees, with all that belongs to a tree of an operating system: ACLs,
//! extended attributes, file flags, holes and hard links.

use std::borrow::Cow;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use nix::fcntl::{AtFlags, OFlag, openat, renameat};
use nix::sys::stat::{Mode, fstat, mkdirat};
use nix::unistd::{UnlinkatFlags, Whence, ftruncate, linkat, lseek, symlinkat, unlinkat};
use sd_basic::acl_util::{Acl, AclEntry, AclPerm, AclTag, AclType, inode_type_can_acl};

use sd_basic::chattr_util::{
    CHATTR_EARLY_FL, ChattrApplyFlags, FS_DIRSYNC_FL, FS_NOATIME_FL, FS_NOCOW_FL, FS_NODUMP_FL,
    FS_PROJINHERIT_FL, FS_SYNC_FL, chattr_full, inode_type_can_chattr, read_attr_fd,
};
use sd_basic::errno::{errno_is_not_supported, errno_of};
use sd_basic::fd_util::fd_reopen;
use sd_basic::fs_util::{
    SymlinkFlags, fchmod_and_chown_with_fallback, futimens_opath, mknodat_atomic, open_mkdir_at,
    readlinkat_bytes, symlinkat_atomic_full, var_tmp_dir,
};
use sd_basic::missing_syscall::{
    FSCONFIG_CMD_CREATE, FSMOUNT_CLOEXEC, FSOPEN_CLOEXEC, MOUNT_ATTR_NODEV, MOUNT_ATTR_NOEXEC,
    MOUNT_ATTR_NOSUID, fsconfig_cmd, fsconfig_set, fsmount, fsopen,
};
use sd_basic::mountpoint_util::{MountId, name_to_handle_at_try_fid};
use sd_basic::path_util::{empty_to_root, path_is_safe, path_join};
use sd_basic::recurse_dir::{
    RecurseDirEvent, RecurseDirFlags, RecurseDirItem, RecurseDirResult, recurse_dir,
};
use sd_basic::rm_rf::{RemoveFlags, rm_rf_children};
use sd_basic::sha256::sha256_direct_hex;
use sd_basic::stat_util::{
    MODE_INVALID, fd_verify_symlink, inode_type_can_hardlink, inode_type_to_string,
};
use sd_basic::tmpfile_util::{
    LinkTmpfileFlags, TmpfileCleanup, link_tmpfile_at, mkdtemp_open, open_tmpfile_linkable_at,
    tempfn_random,
};
use sd_basic::user_util::{GID_INVALID, UID_INVALID, UID_NOBODY, gid_is_valid, uid_is_valid};
use sd_basic::xattr_util::{
    fgetxattr_malloc, listxattr_at_bytes, xattr_is_acl, xattr_is_selinux, xsetxattr, xsetxattr_full,
};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error, log_error_errno, log_error_errno_field,
    log_warning, log_warning_errno,
};

use sd_archive::{AclEntry as ArchiveAcl, AclTag as ArchiveTag, AclType as ArchiveAclType};
use sd_archive::{ArchiveFormat, Entry, Reader, Writer};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct TarFlags: u32 {
        /// Include the label of SELinux.
        const SELINUX = 1 << 0;
        /// Users and groups above 64K become "nobody".
        const SQUASH_UIDS_ABOVE_64K = 1 << 1;
        /// Turn whiteouts of OCI into those of overlayfs.
        const OCI_WHITEOUTS = 1 << 2;
    }
}

const UIDS_64K: u32 = 0x10000;

const CHATTR_TAR_FL: u32 =
    FS_NOATIME_FL | FS_NOCOW_FL | FS_PROJINHERIT_FL | FS_NODUMP_FL | FS_SYNC_FL | FS_DIRSYNC_FL;

fn maybe_squash_id(id: u32, flags: TarFlags) -> u32 {
    if flags.contains(TarFlags::SQUASH_UIDS_ABOVE_64K) && uid_is_valid(id) && id >= UIDS_64K {
        UID_NOBODY
    } else {
        id
    }
}

/// So deep may a tree be that is extracted.
const DEPTH_MAX: usize = 128;

enum InodeFd<'a> {
    /// The directory that everything is extracted to.
    Root(BorrowedFd<'a>),
    Owned(OwnedFd),
}

/// What an entry of the archive says about its inode. It is applied when we are done with the inode.
struct InodeAttributes {
    filetype: libc::mode_t,
    mode: libc::mode_t,
    mtime: libc::timespec,
    uid: libc::uid_t,
    gid: libc::gid_t,
    fflags: u32,
    xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    acl_access: Option<Acl>,
    acl_default: Option<Acl>,
}

const TIMESPEC_OMIT: libc::timespec = libc::timespec {
    tv_sec: 0,
    tv_nsec: libc::UTIME_OMIT,
};

impl InodeAttributes {
    fn new(filetype: libc::mode_t) -> Self {
        Self {
            filetype,
            mode: MODE_INVALID,
            mtime: TIMESPEC_OMIT,
            uid: UID_INVALID,
            gid: GID_INVALID,
            fflags: 0,
            xattrs: Vec::new(),
            acl_access: None,
            acl_default: None,
        }
    }

    /// `archive_entry_read_stat()`: leaves alone what the entry does not say anything about.
    fn read_stat(&mut self, entry: &Entry, flags: TarFlags) {
        self.filetype = entry.filetype();
        self.mode = entry.mode;
        if let Some((tv_sec, ns)) = entry.mtime {
            self.mtime = libc::timespec {
                tv_sec,
                tv_nsec: ns.into(),
            };
        }
        if let Some(uid) = entry.uid {
            self.uid = maybe_squash_id(uid as u32, flags);
        }
        if let Some(gid) = entry.gid {
            self.gid = maybe_squash_id(gid as u32, flags);
        }
        self.fflags = entry.fflags.0 & !entry.fflags.1 & CHATTR_TAR_FL;

        for (name, value) in entry.xattrs() {
            if xattr_is_acl(name)
                || (!flags.contains(TarFlags::SELINUX) && xattr_is_selinux(name))
                || self.xattrs.iter().any(|(n, _)| *n == name)
            {
                continue;
            }
            self.xattrs.push((name.to_owned(), value.to_vec()));
        }

        if let Some(acl) = archive_entry_read_acl(entry, AclType::Access, flags) {
            self.acl_access = Some(acl);
        }
        if let Some(acl) = archive_entry_read_acl(entry, AclType::Default, flags) {
            self.acl_default = Some(acl);
        }
    }
}

fn archive_entry_read_acl(entry: &Entry, ntype: AclType, flags: TarFlags) -> Option<Acl> {
    let of_archive = entry.acl(archive_acl_type(ntype))?;
    let mut entries = Vec::new();
    for next in of_archive {
        let tag = match next.tag {
            ArchiveTag::User => AclTag::User,
            ArchiveTag::Group => AclTag::Group,
            ArchiveTag::UserObj => AclTag::UserObj,
            ArchiveTag::GroupObj => AclTag::GroupObj,
            ArchiveTag::Mask => AclTag::Mask,
            ArchiveTag::Other => AclTag::Other,
        };
        let mut id = UID_INVALID;
        if matches!(tag, AclTag::User | AclTag::Group) {
            id = next.id as u32;
            if !uid_is_valid(id)
                || (flags.contains(TarFlags::SQUASH_UIDS_ABOVE_64K) && id >= UIDS_64K)
            {
                continue;
            }
        }
        let mut perm = AclPerm::empty();
        for (bit, p) in ACL_PERMS {
            perm.set(p, next.permset & bit != 0);
        }
        entries.push(AclEntry { tag, perm, id });
    }
    Some(Acl { entries })
}

/// As in a mode.
const ACL_PERMS: [(u8, AclPerm); 3] = [
    (4, AclPerm::READ),
    (2, AclPerm::WRITE),
    (1, AclPerm::EXECUTE),
];

fn archive_acl_type(type_: AclType) -> ArchiveAclType {
    match type_ {
        AclType::Access => ArchiveAclType::Access,
        AclType::Default => ArchiveAclType::Default,
    }
}

struct OpenInode<'a> {
    fd: InodeFd<'a>,
    /// Relative to the root, which has none.
    path: Option<Vec<u8>>,
    attributes: InodeAttributes,
}

impl OpenInode<'_> {
    fn fd(&self) -> BorrowedFd<'_> {
        match &self.fd {
            InodeFd::Root(fd) => *fd,
            InodeFd::Owned(fd) => fd.as_fd(),
        }
    }

    fn apply_acl(&self, path: &str) -> Result {
        let a = &self.attributes;
        if !inode_type_can_acl(a.filetype) {
            return Ok(());
        }
        let mut r = Ok(());
        if let Some(acl) = &a.acl_access {
            r = r.and(
                acl.set_fd(self.fd())
                    .map_err(|e| log_error_errno!(e, "Failed to adjust ACLs of '{path}'")),
            );
        }
        if a.filetype == libc::S_IFDIR
            && let Some(acl) = &a.acl_default
        {
            r = r.and(
                acl.set_at(self.fd(), AclType::Default)
                    .map_err(|e| log_error_errno!(e, "Failed to adjust default ACLs of '{path}'")),
            );
        }
        r
    }

    /// Goes through all steps, whatever fails, and returns the first error.
    fn finalize(self) -> Result {
        let path = &text(self.path.as_deref().unwrap_or(b"(null)"));
        let a = &self.attributes;
        let mut r = Ok(());

        // The owner comes right before the mode, since changing it may drop the suid and sgid bits. And the mode is only
        // set now, because without privileges we might lose access to a directory by it.
        if uid_is_valid(a.uid) || gid_is_valid(a.gid) || a.mode != MODE_INVALID {
            r = r.and(
                fchmod_and_chown_with_fallback(self.fd(), None, a.mode, a.uid, a.gid)
                    .map(drop)
                    .map_err(|e| {
                        log_error_errno!(e, "Failed to adjust ownership/mode of '{path}'")
                    }),
            );
        }

        r = r.and(
            self.apply_acl(path)
                .map_err(|e| log_error_errno!(e, "Failed to adjust ACL of '{path}'")),
        );

        if a.fflags & !CHATTR_EARLY_FL != 0 && inode_type_can_chattr(a.filetype) {
            r = r.and(chattr_or_warn(self.fd(), a.fflags, !CHATTR_EARLY_FL, path));
        }

        // Whatever we do in a directory changes it.
        if a.mtime.tv_nsec != libc::UTIME_OMIT {
            r = r.and(
                futimens_opath(self.fd(), Some(&[TIMESPEC_OMIT, a.mtime]))
                    .map_err(|e| log_error_errno!(e, "Failed to adjust mtime of '{path}'")),
            );
        }

        // Some of them can make us lose access to the inode.
        for (name, value) in &a.xattrs {
            r = r.and(
                xsetxattr_full(self.fd(), "", libc::AT_EMPTY_PATH, name, value, 0).map_err(|e| {
                    let name = text(name);
                    log_error_errno!(e, "Failed to set xattr '{name}' of '{path}'")
                }),
            );
        }
        r
    }
}

fn chattr_or_warn(fd: BorrowedFd, fflags: u32, mask: u32, path: &str) -> Result {
    let bitwise = ChattrApplyFlags::FALLBACK_BITWISE;
    match chattr_full(fd, "", fflags, fflags & mask, bitwise) {
        Ok(_) => Ok(()),
        Err(e) if errno_is_not_supported(e) => {
            log_warning_errno!(e, "Failed to apply chattr of '{path}', ignoring");
            Ok(())
        }
        Err(e) => Err(log_error_errno!(e, "Failed to adjust chattr of '{path}'")),
    }
}

/// Has `create` make an inode that replaces `filename` in `parent_fd`. Names of files need not be UTF-8, but what makes
/// inodes wants text, so any other name comes with a rename.
fn create_inode(
    parent_fd: BorrowedFd,
    filename: &[u8],
    create: impl FnOnce(&str) -> Result,
) -> Result {
    if let Ok(filename) = str::from_utf8(filename) {
        return create(filename);
    }
    let tmp = tempfn_random(&ascii(filename), None)?;
    create(&tmp)?;
    renameat(parent_fd, tmp.as_str(), parent_fd, filename).inspect_err(|_| {
        let _ = unlinkat(parent_fd, tmp.as_str(), UnlinkatFlags::NoRemoveDir);
    })
}

/// A file to be moved to its name by [`install_tmpfile`].
fn create_tmpfile<'a>(
    parent_fd: BorrowedFd<'a>,
    filename: &[u8],
) -> Result<(OwnedFd, TmpfileCleanup<'a>)> {
    let flags = OFlag::O_CLOEXEC | OFlag::O_WRONLY;
    let (fd, tmp) = open_tmpfile_linkable_at(parent_fd, &ascii(filename), flags)?;
    Ok((fd, TmpfileCleanup::new(parent_fd, tmp)))
}

fn install_tmpfile(
    fd: BorrowedFd,
    mut tmp: TmpfileCleanup,
    parent_fd: BorrowedFd,
    filename: &[u8],
) -> Result {
    create_inode(parent_fd, filename, |filename| {
        let replace = LinkTmpfileFlags::REPLACE;
        link_tmpfile_at(fd, parent_fd, tmp.path(), filename, replace)
    })
    .map_err(|e| match (e, tmp.path()) {
        // linkat_replace()
        (Errno::EISDIR, None) => Errno::EEXIST,
        _ => e,
    })?;
    tmp.disarm();
    Ok(())
}

fn archive_unpack_regular(
    archive: &mut Reader,
    parent_fd: BorrowedFd,
    filename: &[u8],
    path: &str,
    fflags: u32,
) -> Result<OwnedFd> {
    let (fd, tmp) = create_tmpfile(parent_fd, filename)
        .map_err(|e| log_error_errno!(e, "Failed to create regular file '{path}'"))?;

    if fflags & CHATTR_EARLY_FL != 0 {
        chattr_or_warn(fd.as_fd(), fflags, CHATTR_EARLY_FL, path)?;
    }

    archive.read_data_into_fd(fd.as_fd()).map_err(|message| {
        log_error!("Failed to unpack regular file '{path}': {message}");
        Errno::ENOTRECOVERABLE
    })?;

    // The library leaves out a hole at the end.
    let l = lseek(&fd, 0, Whence::SeekCur).map_err(|e| {
        log_error_errno!(e, "Failed to determine current file position in '{path}'")
    })?;
    ftruncate(&fd, l)
        .map_err(|e| log_error_errno!(e, "Failed to truncate regular file '{path}' to {l}"))?;

    install_tmpfile(fd.as_fd(), tmp, parent_fd, filename)
        .map_err(|e| log_error_errno!(e, "Failed to install regular file '{path}'"))?;
    Ok(fd)
}

/// Only the attributes that overlayfs looks at when it is mounted with "userxattr", which works without privileges.
/// Those for the other case would be ignored then, and visible.
fn overlayfs_fsetfattr(path: &str, fd: BorrowedFd, name: &str, value: &str) -> Result {
    let n = format!("user.overlay.{name}");
    xsetxattr(fd, "", libc::AT_EMPTY_PATH, &n, value)
        .map_err(|e| log_error_errno!(e, "Failed to set '{n}' xattr on file '{path}'"))
}

fn archive_unpack_whiteout(
    parent_fd: BorrowedFd,
    parent_path: &str,
    filename: &[u8],
    path: &str,
) -> Result {
    let (fd, tmp) = create_tmpfile(parent_fd, filename)
        .map_err(|e| log_error_errno!(e, "Failed to create whiteout file for '{path}'"))?;

    overlayfs_fsetfattr(path, fd.as_fd(), "whiteout", "y")?;
    // The documentation of overlayfs wants the parent marked as well.
    overlayfs_fsetfattr(parent_path, parent_fd, "opaque", "x")?;

    install_tmpfile(fd.as_fd(), tmp, parent_fd, filename)
        .map_err(|e| log_error_errno!(e, "Failed to install regular file '{path}'"))
}

fn archive_unpack_opaque(parent_fd: BorrowedFd, parent_path: &str) -> Result {
    overlayfs_fsetfattr(parent_path, parent_fd, "opaque", "y")
}

fn open_directory(parent_fd: BorrowedFd, filename: &[u8]) -> Result<OwnedFd> {
    if let Ok(filename) = str::from_utf8(filename) {
        return open_mkdir_at(parent_fd, filename, OFlag::O_CLOEXEC, 0o700);
    }
    match mkdirat(parent_fd, filename, Mode::from_bits_truncate(0o700)) {
        Ok(()) | Err(Errno::EEXIST) => {}
        Err(e) => return Err(e),
    }
    let flags = OFlag::O_CLOEXEC | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW;
    openat(parent_fd, filename, flags, Mode::empty()).map_err(|e| match e {
        Errno::ELOOP | Errno::ENOTDIR => Errno::EEXIST,
        e => e,
    })
}

/// Unlike everything else a directory is not replaced, one that exists is used.
fn archive_unpack_directory(
    parent_fd: BorrowedFd,
    filename: &[u8],
    path: &str,
    fflags: u32,
) -> Result<OwnedFd> {
    let fd = open_directory(parent_fd, filename)
        .map_err(|e| log_error_errno!(e, "Failed to create directory '{path}'"))?;
    if fflags & CHATTR_EARLY_FL != 0 {
        chattr_or_warn(fd.as_fd(), fflags, CHATTR_EARLY_FL, path)?;
    }
    Ok(fd)
}

fn open_path_nofollow(parent_fd: BorrowedFd, filename: &[u8]) -> Result<OwnedFd> {
    let flags = OFlag::O_CLOEXEC | OFlag::O_PATH | OFlag::O_NOFOLLOW;
    openat(parent_fd, filename, flags, Mode::empty())
}

fn archive_unpack_symlink(
    entry: &Entry,
    parent_fd: BorrowedFd,
    filename: &[u8],
    path: &str,
) -> Result<OwnedFd> {
    let Some(target) = entry.symlink() else {
        return Err(log_error_errno!(
            Errno::ENOTRECOVERABLE,
            "Failed to get symlink target for '{path}'"
        ));
    };
    match str::from_utf8(target) {
        Ok(target) => create_inode(parent_fd, filename, |filename| {
            symlinkat_atomic_full(target, parent_fd, filename, SymlinkFlags::empty())
        }),
        Err(_) => tempfn_random(&ascii(filename), None).and_then(|tmp| {
            symlinkat(target, parent_fd, tmp.as_str())?;
            renameat(parent_fd, tmp.as_str(), parent_fd, filename).inspect_err(|_| {
                let _ = unlinkat(parent_fd, tmp.as_str(), UnlinkatFlags::NoRemoveDir);
            })
        }),
    }
    .map_err(|e| {
        let target = text(target);
        log_error_errno!(e, "Failed to create symlink '{path}' → '{target}'")
    })?;
    let fd = open_path_nofollow(parent_fd, filename)
        .map_err(|e| log_error_errno!(e, "Failed to open symlink '{path}' we just created"))?;
    fd_verify_symlink(fd.as_fd())
        .map_err(|e| log_error_errno!(e, "Symlink '{path}' we just created is not a symlink"))?;
    Ok(fd)
}

fn archive_unpack_special_inode(
    entry: &Entry,
    parent_fd: BorrowedFd,
    filename: &[u8],
    path: &str,
    filetype: libc::mode_t,
) -> Result<OwnedFd> {
    let (major, minor) = match filetype {
        libc::S_IFCHR | libc::S_IFBLK => entry.rdev.unwrap_or_default(),
        _ => (0, 0),
    };
    create_inode(parent_fd, filename, |filename| {
        mknodat_atomic(parent_fd, filename, filetype, libc::makedev(major, minor))
    })
    .map_err(|e| log_error_errno!(e, "Failed to create special node '{path}'"))?;
    let fd = open_path_nofollow(parent_fd, filename)
        .map_err(|e| log_error_errno!(e, "Failed to open special node '{path}' we just created"))?;
    let st = fstat(&fd).map_err(|e| log_error_errno!(e, "Failed to fstat() '{path}'"))?;
    if (st.st_mode ^ filetype) & libc::S_IFMT != 0 {
        return Err(log_error_errno!(
            Errno::ENODEV,
            "Special node '{path}' we just created is of a wrong type"
        ));
    }
    Ok(fd)
}

/// For messages.
fn text(b: &[u8]) -> Cow<'_, str> {
    String::from_utf8_lossy(b)
}

/// Text of the same length, in which one byte that is not ASCII is as good as another.
fn ascii(b: &[u8]) -> String {
    b.iter()
        .map(|b| if b.is_ascii() { char::from(*b) } else { 'x' })
        .collect()
}

fn is_safe(path: &[u8]) -> bool {
    path_is_safe(&ascii(path))
}

/// The names in a path that [`is_safe`].
fn components(path: &[u8]) -> Vec<&[u8]> {
    path.split(|b| *b == b'/')
        .filter(|c| !c.is_empty() && *c != b".")
        .collect()
}

/// `None` for the root. Our archives have "./" in front of all paths.
fn archive_entry_pathname_safe(entry: &Entry) -> Result<Option<Vec<u8>>> {
    let p = entry.pathname.as_deref().ok_or(Errno::EBADMSG)?;
    let e = p.strip_prefix(b"./").unwrap_or(p);
    if e.is_empty() {
        return Ok(None);
    }
    if !is_safe(e) {
        return Err(Errno::EBADMSG);
    }
    Ok(Some(e.to_owned()))
}

/// Opens an inode without following any symlink, and also the directory it is in, for its name in it.
fn open_inode<'a>(
    tree_fd: BorrowedFd,
    components: &[&'a [u8]],
) -> Result<(OwnedFd, OwnedFd, &'a [u8])> {
    let (name, parents) = components.split_last().ok_or(Errno::EISDIR)?;
    let mut parent = fd_reopen(
        tree_fd,
        OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
    )?;
    for p in parents {
        let fd = open_path_nofollow(parent.as_fd(), p)?;
        match fstat(&fd)?.st_mode & libc::S_IFMT {
            libc::S_IFDIR => {}
            libc::S_IFLNK => return Err(Errno::ELOOP),
            _ => return Err(Errno::ENOTDIR),
        }
        parent = fd;
    }
    Ok((open_path_nofollow(parent.as_fd(), name)?, parent, name))
}

fn archive_unpack_hardlink(
    entry: &Entry,
    tree_fd: BorrowedFd,
    parent_fd: BorrowedFd,
    filename: &[u8],
    path: &str,
) -> Result {
    let Some(h) = entry.hardlink() else {
        log_error!("No hardlink target in hardlink entry, refusing.");
        return Err(Errno::EBADMSG);
    };
    let h = h.strip_prefix(b"./").unwrap_or(h);
    let target = &text(h);
    if !is_safe(h) {
        log_error!("Invalid hardlink path name '{target}' in entry, refusing.");
        return Err(Errno::EBADMSG);
    }
    let (target_fd, target_parent_fd, name) = open_inode(tree_fd, &components(h)).map_err(|e| {
        log_error_errno!(
            e,
            "Failed to find inode '{target}' which shall be hardlinked as '{path}'"
        )
    })?;
    let st =
        fstat(&target_fd).map_err(|e| log_error_errno!(e, "Failed to stat inode '{target}'"))?;
    if !inode_type_can_hardlink(st.st_mode) {
        return Err(log_error_errno!(
            Errno::EBADF,
            "Refusing to hardlink inode '{target}' of type '{}'",
            inode_type_to_string(st.st_mode).unwrap_or("(null)")
        ));
    }

    let failed = |e| log_error_errno!(e, "Failed to hardlink inode '{target}' as '{path}'");
    match linkat(&target_fd, "", parent_fd, filename, AtFlags::AT_EMPTY_PATH) {
        Ok(()) => return Ok(()),
        // That is what we get without CAP_DAC_READ_SEARCH, which linking by descriptor may take.
        Err(Errno::ENOENT) => {}
        Err(e) => return Err(failed(e)),
    }
    linkat(
        &target_parent_fd,
        name,
        parent_fd,
        filename,
        AtFlags::empty(),
    )
    .map_err(failed)
}

/// Creates the inode that an entry is about. `None` for a whiteout, which removes one.
fn archive_unpack_inode(
    archive: &mut Reader,
    entry: &Entry,
    parent: &OpenInode,
    filename: &[u8],
    path: &str,
    attributes: &InodeAttributes,
    flags: TarFlags,
) -> Result<Option<OwnedFd>> {
    let parent_fd = parent.fd();
    let parent_path = parent.path.as_deref().map(text);
    let parent_path = parent_path.as_deref();
    let filetype = attributes.filetype;
    match filetype {
        libc::S_IFREG => {
            if flags.contains(TarFlags::OCI_WHITEOUTS) {
                if filename == b".wh..wh..opq" {
                    archive_unpack_opaque(parent_fd, empty_to_root(parent_path))?;
                    return Ok(None);
                }
                if let Some(w) = filename.strip_prefix(b".wh.") {
                    if !is_safe(w) || w == b"." {
                        let filename = text(filename);
                        log_error!("Invalid whiteout file entry '{filename}', refusing.");
                        return Err(Errno::EBADMSG);
                    }
                    archive_unpack_whiteout(parent_fd, empty_to_root(parent_path), w, path)?;
                    return Ok(None);
                }
            }
            archive_unpack_regular(archive, parent_fd, filename, path, attributes.fflags)
        }
        libc::S_IFDIR => archive_unpack_directory(parent_fd, filename, path, attributes.fflags),
        libc::S_IFLNK => archive_unpack_symlink(entry, parent_fd, filename, path),
        libc::S_IFCHR | libc::S_IFBLK | libc::S_IFIFO | libc::S_IFSOCK => {
            archive_unpack_special_inode(entry, parent_fd, filename, path, filetype)
        }
        _ => {
            log_error!("Unexpected file type {filetype} of '{path}', refusing.");
            Err(Errno::ENOTRECOVERABLE)
        }
    }
    .map(Some)
}

/// Extracts an archive in one of the formats of tar or cpio, not compressed, into a directory.
pub fn tar_x(input_fd: BorrowedFd, tree_fd: BorrowedFd, flags: TarFlags) -> Result {
    let mut archive =
        Reader::new(input_fd).map_err(failed("Failed to initialize archive context"))?;

    // From the root to the inode of the last entry.
    let mut open_inodes = vec![OpenInode {
        fd: InodeFd::Root(tree_fd),
        path: None,
        attributes: InodeAttributes::new(libc::S_IFDIR),
    }];

    loop {
        let next = archive.next_entry().map_err(|message| {
            log_error!("Failed to parse archive: {message}");
            Errno::EBADMSG
        })?;
        let Some((entry, warning)) = next else {
            break;
        };
        let p = archive_entry_pathname_safe(&entry).inspect_err(|r| {
            log_error_errno_field!(r, "Invalid path name in entry, refusing.");
        })?;
        if let Some(warning) = warning {
            log_warning!(
                "Non-critical error found while parsing '{}' from the archive, ignoring: {warning}",
                text(p.as_deref().unwrap_or(b"."))
            );
        }
        let Some(p) = p else {
            let root = &mut open_inodes[0].attributes;
            root.read_stat(&entry, flags);
            if root.filetype != libc::S_IFDIR {
                log_error!("Archives root inode is not a directory, refusing.");
                return Err(Errno::EBADMSG);
            }
            continue;
        };

        // The part that is open already. What was extracted before and is no parent of this is finished.
        let elements = components(&p);
        let mut i = 1;
        while let Some(path) = open_inodes.get(i).and_then(|o| o.path.as_deref())
            && i < elements.len()
            && components(path) == elements[..i]
        {
            i += 1;
        }
        while open_inodes.len() > i {
            if let Some(inode) = open_inodes.pop() {
                inode.finalize()?;
            }
        }

        for (at, e) in elements.iter().enumerate().skip(i - 1) {
            if open_inodes.len() >= DEPTH_MAX {
                log_error!(
                    "Archive's directory tree nested too deeply, refusing to descend more than {DEPTH_MAX} levels."
                );
                return Err(Errno::E2BIG);
            }
            let parent = &open_inodes[open_inodes.len() - 1];
            let path = elements[..=at].join(&b'/');
            let j = text(&path);

            let mut attributes = InodeAttributes::new(libc::S_IFDIR);
            let fd = if at + 1 == elements.len() {
                if entry.is_hardlink() {
                    archive_unpack_hardlink(&entry, tree_fd, parent.fd(), e, &j)?;
                    continue;
                }
                attributes.read_stat(&entry, flags);
                archive_unpack_inode(&mut archive, &entry, parent, e, &j, &attributes, flags)?
            } else {
                // The archive has not mentioned it so far.
                let fd = open_directory(parent.fd(), e)
                    .map_err(|e| log_error_errno!(e, "Failed to create directory '{j}'"))?;
                Some(fd)
            };
            if let Some(fd) = fd {
                open_inodes.push(OpenInode {
                    fd: InodeFd::Owned(fd),
                    path: Some(path),
                    attributes,
                });
            }
        }
    }

    // The innermost first.
    let mut r = Ok(());
    while let Some(inode) = open_inodes.pop() {
        r = r.and(inode.finalize());
    }
    r
}

/// A tmpfs for [`tar_c`] to remember hard links in, which goes away with the descriptor. That requires privileges in
/// our user namespace, so who drops them has to do this before.
pub fn tar_hardlink_db_new() -> Result<OwnedFd> {
    let superblock_fd = fsopen("tmpfs", FSOPEN_CLOEXEC)
        .map_err(|e| log_debug_errno!(e, "Failed to allocate tmpfs superblock"))?;
    let _ = fsconfig_set(superblock_fd.as_fd(), "source", Some("hardlink"));
    let _ = fsconfig_set(superblock_fd.as_fd(), "mode", Some("0700"));
    fsconfig_cmd(superblock_fd.as_fd(), FSCONFIG_CMD_CREATE)
        .map_err(|e| log_debug_errno!(e, "Failed to finalize superblock"))?;
    fsmount(
        superblock_fd.as_fd(),
        FSMOUNT_CLOEXEC,
        MOUNT_ATTR_NODEV | MOUNT_ATTR_NOEXEC | MOUNT_ATTR_NOSUID,
    )
    .map_err(|e| log_debug_errno!(e, "Failed to turn tmpfs superblock into mount"))
}

/// Symlinks that are named after an inode and point to the path where we saw it first.
enum HardlinkDb<'a> {
    None,
    Borrowed(BorrowedFd<'a>),
    /// Ours, and if it is not a file system of its own its path.
    Owned(Option<OwnedFd>, Option<String>),
}

impl Drop for HardlinkDb<'_> {
    fn drop(&mut self) {
        if let Self::Owned(fd, path) = self {
            if let Some(fd) = fd.take() {
                let _ = rm_rf_children(fd, RemoveFlags::PHYSICAL, None);
            }
            if let Some(path) = path {
                let _ = std::fs::remove_dir(path);
            }
        }
    }
}

impl HardlinkDb<'_> {
    fn new_own() -> Result<Self> {
        let e = match tar_hardlink_db_new() {
            Ok(fd) => return Ok(Self::Owned(Some(fd), None)),
            Err(e) => e,
        };
        log_debug_errno!(
            e,
            "Failed to allocate tmpfs superblock for hardlink db, falling back to temporary directory"
        );
        let vt = var_tmp_dir()
            .map_err(|e| log_error_errno!(e, "Failed to determine /var/tmp/ directory"))?;
        let template = path_join(&[&vt, "make-tar-XXXXXX"]);
        let (fd, path) = mkdtemp_open(Some(&template), OFlag::empty())
            .map_err(|e| log_error_errno!(e, "Failed to make hardlink database directory"))?;
        Ok(Self::Owned(Some(fd), Some(path)))
    }

    fn fd(&self) -> Option<BorrowedFd<'_>> {
        match self {
            Self::None => None,
            Self::Borrowed(fd) => Some(*fd),
            Self::Owned(fd, _) => fd.as_ref().map(|fd| fd.as_fd()),
        }
    }
}

/// These messages are not about an errno.
fn failed(what: &str) -> impl Fn(sd_archive::Error) -> Errno + '_ {
    move |message| {
        log_error!("{what}: {message}");
        Errno::ENOTRECOVERABLE
    }
}

struct MakeArchiveData<'a> {
    archive: Writer<'a>,
    flags: TarFlags,
    hardlink_db: HardlinkDb<'a>,
}

impl MakeArchiveData<'_> {
    /// The path under which the inode is in the archive already. If it is not it is remembered for the next time.
    fn hardlink_lookup(
        &mut self,
        inode_fd: BorrowedFd,
        sx: &libc::statx,
        path: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        if sx.stx_mask & libc::STATX_NLINK != 0 && sx.stx_nlink == 1
            || !inode_type_can_hardlink(sx.stx_mode.into())
        {
            return Ok(None);
        }
        let h = name_to_handle_at_try_fid(inode_fd, "", MountId::PreferUnique, libc::AT_EMPTY_PATH)
            .map_err(|e| log_error_errno!(e, "Failed to get file handle of file"))?;
        let mnt_id = match (h.unique_mnt_id, h.mnt_id) {
            (Some(id), _) => id.to_string(),
            (None, id) => id.unwrap_or_default().to_string(),
        };
        let name = format!(
            "{mnt_id}:{}:{}",
            h.handle.handle_type,
            sha256_direct_hex(&h.handle.bytes)
        );

        let db = &mut self.hardlink_db;
        match db.fd() {
            None => *db = HardlinkDb::new_own()?,
            Some(fd) => match readlinkat_bytes(fd, &name) {
                Ok(p) => {
                    log_debug!("hardlinkdb: found {name} → {}", text(&p));
                    return Ok(Some(p));
                }
                Err(Errno::ENOENT) => {}
                Err(e) => {
                    return Err(log_error_errno!(e, "Failed to read symlink '{name}'"));
                }
            },
        }
        let fd = db.fd().ok_or(Errno::EBADF)?;
        let target = text(path);
        symlinkat(path, fd, name.as_str())
            .map_err(|e| log_error_errno!(e, "Failed to create symlink '{name}' → '{target}'"))?;
        log_debug!("hardlinkdb: created {name} → {target}");
        Ok(None)
    }

    fn archive_item(&mut self, event: RecurseDirEvent, item: &RecurseDirItem) -> Result {
        if !matches!(event, RecurseDirEvent::Enter | RecurseDirEvent::Entry) {
            return Ok(());
        }
        let (Some(inode_fd), Some(sx)) = (item.inode_fd, item.sx) else {
            return Ok(());
        };
        let path = item.path.unwrap_or(".");
        let path_bytes = item.path_bytes.unwrap_or(b".");
        if !filter_item(inode_fd, sx, path)? {
            return Ok(());
        }
        let mode: libc::mode_t = sx.stx_mode.into();
        let kind = mode & libc::S_IFMT;
        let has = |mask| sx.stx_mask & mask != 0;

        log_debug!("Archiving '{path}'...");
        let mut entry = Entry::new();
        entry.pathname = Some(path_bytes.into());
        if let Some(hardlink) = self.hardlink_lookup(inode_fd, sx, path_bytes)? {
            entry.set_hardlink(&hardlink);
            return self
                .archive
                .write_header(&entry)
                .map_err(failed("Failed to write archive entry header"));
        }

        entry.set_filetype(mode);
        if kind != libc::S_IFLNK {
            entry.set_perm(mode);
        }
        if has(libc::STATX_UID) {
            entry.uid = Some(maybe_squash_id(sx.stx_uid, self.flags).into());
        }
        if has(libc::STATX_GID) {
            entry.gid = Some(maybe_squash_id(sx.stx_gid, self.flags).into());
        }
        if kind == libc::S_IFREG {
            if !has(libc::STATX_SIZE) {
                log_error!("Unable to determine file size of '{path}'.");
                return Err(Errno::EIO);
            }
            entry.set_size(sx.stx_size as i64);
        }
        if matches!(kind, libc::S_IFCHR | libc::S_IFBLK) {
            entry.rdev = Some((sx.stx_rdev_major, sx.stx_rdev_minor));
        }
        // Not the times of access and creation, so that the result can be reproduced to some degree.
        if has(libc::STATX_MTIME) {
            entry.mtime = Some((sx.stx_mtime.tv_sec, sx.stx_mtime.tv_nsec));
        }
        if has(libc::STATX_CTIME) {
            entry.ctime = Some((sx.stx_ctime.tv_sec, sx.stx_ctime.tv_nsec));
        }
        if kind == libc::S_IFLNK {
            let target = readlinkat_bytes(inode_fd, "")
                .map_err(|e| log_error_errno!(e, "Failed to read symlink target of '{path}'"))?;
            entry.set_symlink(&target);
        }
        if inode_type_can_acl(mode) {
            self.add_acls(&mut entry, inode_fd, mode, path)?;
        }
        self.add_xattrs(&mut entry, inode_fd, path)?;

        let mut data = None;
        if kind == libc::S_IFREG {
            let fd = fd_reopen(inode_fd, OFlag::O_RDONLY | OFlag::O_CLOEXEC)
                .map_err(|e| log_error_errno!(e, "Failed to open '{path}'"))?;
            archive_generate_sparse(&mut entry, fd.as_fd())?;
            data = Some(File::from(fd));
        }
        if inode_type_can_chattr(mode) {
            let fd = data.as_ref().map_or(inode_fd, |f| f.as_fd());
            match read_attr_fd(fd) {
                Ok(f) => entry.fflags = (f & CHATTR_TAR_FL, 0),
                Err(e) if errno_is_not_supported(e) => {}
                Err(e) => {
                    return Err(log_error_errno!(e, "Failed to read file flags of '{path}'"));
                }
            }
        }
        self.archive
            .write_header(&entry)
            .map_err(failed("Failed to write archive entry header"))?;

        let Some(mut data) = data else { return Ok(()) };
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let n = data
                .read(&mut buffer)
                .map_err(|e| log_error_errno!(errno_of(&e), "Failed to read '{path}'"))?;
            if n == 0 {
                return Ok(());
            }
            self.archive
                .write_data(&buffer[..n])
                .map_err(failed("Failed to write archive data"))?;
        }
    }

    fn add_acls(
        &self,
        entry: &mut Entry,
        inode_fd: BorrowedFd,
        mode: libc::mode_t,
        path: &str,
    ) -> Result {
        let get = |type_| match Acl::get_at(inode_fd, type_) {
            Err(e) if errno_is_not_supported(e) => Ok(Acl {
                entries: Vec::new(),
            }),
            r => r.map_err(|e| log_error_errno!(e, "Failed read access ACLs of '{path}'")),
        };
        let is_dir = mode & libc::S_IFMT == libc::S_IFDIR;
        let access = get(AclType::Access)?;
        let default = if is_dir {
            get(AclType::Default)?
        } else {
            Acl {
                entries: Vec::new(),
            }
        };
        // Three are nothing but the mode.
        if access.entries.len() <= 3 && default.entries.is_empty() {
            return Ok(());
        }
        archive_write_acl(entry, AclType::Access, &access, self.flags)?;
        if is_dir {
            archive_write_acl(entry, AclType::Default, &default, self.flags)?;
        }
        Ok(())
    }

    fn add_xattrs(&self, entry: &mut Entry, inode_fd: BorrowedFd, path: &str) -> Result {
        let names = match listxattr_at_bytes(inode_fd, "", libc::AT_EMPTY_PATH) {
            Ok(l) => l,
            Err(e) if errno_is_not_supported(e) || e == Errno::ENODATA => return Ok(()),
            Err(e) => {
                return Err(log_error_errno!(e, "Failed to read xattr list of '{path}'"));
            }
        };
        for name in names {
            if xattr_is_acl(&name)
                || !self.flags.contains(TarFlags::SELINUX) && xattr_is_selinux(&name)
            {
                continue;
            }
            match fgetxattr_malloc(inode_fd, &name) {
                Ok(value) => entry.add_xattr(&name, &value),
                Err(Errno::ENODATA) => {} // deleted meanwhile
                Err(e) => {
                    let name = text(&name);
                    return Err(log_error_errno!(
                        e,
                        "Failed to read xattr '{name}' of '{path}'"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Sockets and the like have no place in an archive.
fn filter_item(inode_fd: BorrowedFd, sx: &libc::statx, path: &str) -> Result<bool> {
    let mode = if sx.stx_mask & libc::STATX_TYPE != 0 {
        sx.stx_mode.into()
    } else {
        fstat(inode_fd)
            .map_err(|e| log_error_errno!(e, "Failed to stat '{path}'"))?
            .st_mode
    };
    if matches!(mode & libc::S_IFMT, libc::S_IFSOCK | libc::S_IFIFO | 0) {
        log_debug!(
            "Skipping '{path}' ({}).",
            inode_type_to_string(mode).unwrap_or("unknown")
        );
        return Ok(false);
    }
    Ok(true)
}

/// Tells which parts of the file have data, unless that is all of it.
fn archive_generate_sparse(entry: &mut Entry, fd: BorrowedFd) -> Result {
    let end = lseek(fd, 0, Whence::SeekEnd)
        .map_err(|e| log_error_errno!(e, "Failed to issue SEEK_END"))?;
    let mut c = 0;
    loop {
        let h = match lseek(fd, c, Whence::SeekHole) {
            Ok(h) => h,
            Err(Errno::ENXIO) => {
                if end > c && c != 0 {
                    log_debug!("final sparse block {c}…{end}");
                    entry.add_sparse(c, end - c);
                }
                break;
            }
            Err(e) => return Err(log_error_errno!(e, "Failed to issue SEEK_HOLE")),
        };
        if h > c {
            log_debug!("inner sparse block {c}…{h} ({})", h - c);
            entry.add_sparse(c, h - c);
        }
        c = match lseek(fd, h, Whence::SeekData) {
            Ok(c) => c,
            Err(Errno::ENXIO) => break,
            Err(e) => return Err(log_error_errno!(e, "Failed to issue SEEK_DATA")),
        };
    }
    lseek(fd, 0, Whence::SeekSet)
        .map_err(|e| log_error_errno!(e, "Failed to reset seek offset"))?;
    Ok(())
}

fn archive_write_acl(entry: &mut Entry, type_: AclType, acl: &Acl, flags: TarFlags) -> Result {
    for e in &acl.entries {
        let tag = match e.tag {
            AclTag::UserObj => ArchiveTag::UserObj,
            AclTag::User => ArchiveTag::User,
            AclTag::GroupObj => ArchiveTag::GroupObj,
            AclTag::Group => ArchiveTag::Group,
            AclTag::Mask => ArchiveTag::Mask,
            AclTag::Other => ArchiveTag::Other,
        };
        let mut qualifier = UID_INVALID;
        if matches!(e.tag, AclTag::User | AclTag::Group) {
            qualifier = e.id;
            if !uid_is_valid(qualifier)
                || flags.contains(TarFlags::SQUASH_UIDS_ABOVE_64K) && qualifier >= UIDS_64K
            {
                continue;
            }
        }
        let bits = ACL_PERMS.iter().filter(|(_, p)| e.perm.contains(*p));
        let entry_of_acl = ArchiveAcl {
            tag,
            permset: bits.map(|(bit, _)| bit).sum(),
            id: qualifier as i32,
        };
        if !entry.add_acl(archive_acl_type(type_), entry_of_acl) {
            log_error!("Failed to add ACL entry.");
            return Err(Errno::ENOTRECOVERABLE);
        }
    }
    Ok(())
}

/// Writes an archive of the directory. The format is the one that the suffix of `filename` stands for, and pax without
/// one. Hard links are found with `hardlink_db_fd`, a directory that is not cleaned up here, or with one of our own.
pub fn tar_c(
    tree_fd: BorrowedFd,
    output_fd: BorrowedFd,
    filename: Option<&str>,
    hardlink_db_fd: Option<BorrowedFd>,
    flags: TarFlags,
) -> Result {
    let archive = ArchiveFormat::new(filename)
        .map_err(failed("Failed to set libarchive output format"))?
        .open(output_fd)
        .map_err(failed("Failed to set libarchive output file"))?;

    let mut data = MakeArchiveData {
        archive,
        flags,
        hardlink_db: hardlink_db_fd.map_or(HardlinkDb::None, HardlinkDb::Borrowed),
    };
    let mask = libc::STATX_TYPE
        | libc::STATX_MODE
        | libc::STATX_UID
        | libc::STATX_GID
        | libc::STATX_SIZE
        | libc::STATX_ATIME
        | libc::STATX_CTIME;
    recurse_dir(
        tree_fd,
        Some("."),
        mask,
        None,
        RecurseDirFlags::SORT | RecurseDirFlags::INODE_FD | RecurseDirFlags::TOPLEVEL,
        &mut |event, item| {
            data.archive_item(event, item)
                .map(|()| RecurseDirResult::Continue)
        },
    )
    .map_err(|e| log_error_errno!(e, "Failed to make archive"))?;
    data.archive
        .finish()
        .map_err(failed("Unable to finish writing archive"))
}

/// Names in archives are converted to and from the character set of the environment, else those that are not ASCII are an error.
/// For the start of a program, as long as there is only one thread.
pub fn setlocale_from_environment() {
    // SAFETY: an empty string is valid, and no other thread exists.
    unsafe { libc::setlocale(libc::LC_ALL, c"".as_ptr()) };
}

#[cfg(test)]
#[path = "tests/tar_util.rs"]
mod tests;
