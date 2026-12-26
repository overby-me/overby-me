//! `src/shared/acl-util.c`: access control lists. These are read and written in the format of the
//! extended attribute, without libacl.

use std::os::fd::{AsRawFd, BorrowedFd};

use nix::sys::stat::{Mode, fchmod, fstat};

use crate::errno::errno_is_not_supported;
use crate::user_util::{gid_to_name, in_gid};
use crate::xattr_util::{fgetxattr_malloc, getxattr_at_malloc, getxattr_malloc, xsetxattr_full};
use crate::{Errno, Result};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct AclPerm: u16 {
        const EXECUTE = 1;
        const WRITE = 2;
        const READ = 4;
    }
}

/// Numbered and sorted as the kernel has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u16)]
pub enum AclTag {
    UserObj = 0x01,
    User = 0x02,
    GroupObj = 0x04,
    Group = 0x08,
    /// Limits all entries but `UserObj` and `Other`.
    Mask = 0x10,
    Other = 0x20,
}

const UNDEFINED_ID: u32 = u32::MAX;
const XATTR_VERSION: u32 = 2;
const XATTR_ACCESS: &str = "system.posix_acl_access";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AclEntry {
    pub tag: AclTag,
    pub perm: AclPerm,
    /// Of a `User` or `Group`.
    pub id: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Acl {
    pub entries: Vec<AclEntry>,
}

impl Acl {
    /// The list a file has that only has a mode.
    pub fn from_mode(mode: libc::mode_t) -> Self {
        let entry = |tag, shift: u32| AclEntry {
            tag,
            perm: AclPerm::from_bits_truncate((mode >> shift) as u16),
            id: UNDEFINED_ID,
        };
        Self {
            entries: vec![
                entry(AclTag::UserObj, 6),
                entry(AclTag::GroupObj, 3),
                entry(AclTag::Other, 0),
            ],
        }
    }

    fn from_xattr(value: &[u8]) -> Result<Self> {
        let (version, entries) = value.split_first_chunk::<4>().ok_or(Errno::EINVAL)?;
        let (entries, rest) = entries.as_chunks::<8>();
        if u32::from_le_bytes(*version) != XATTR_VERSION || !rest.is_empty() {
            return Err(Errno::EINVAL);
        }
        let entries = entries.iter().map(|e| {
            let tag = match u16::from_le_bytes([e[0], e[1]]) {
                0x01 => AclTag::UserObj,
                0x02 => AclTag::User,
                0x04 => AclTag::GroupObj,
                0x08 => AclTag::Group,
                0x10 => AclTag::Mask,
                0x20 => AclTag::Other,
                _ => return Err(Errno::EINVAL),
            };
            let perm = AclPerm::from_bits_truncate(u16::from_le_bytes([e[2], e[3]]));
            Ok(AclEntry {
                tag,
                perm,
                id: u32::from_le_bytes([e[4], e[5], e[6], e[7]]),
            })
        });
        Ok(Self {
            entries: entries.collect::<Result<_>>()?,
        })
    }

    /// The kernel insists on the order.
    fn to_xattr(&self) -> Vec<u8> {
        let mut entries = self.entries.clone();
        entries.sort_by_key(|e| (e.tag, e.id));
        let mut value = XATTR_VERSION.to_le_bytes().to_vec();
        for e in entries {
            value.extend_from_slice(&(e.tag as u16).to_le_bytes());
            value.extend_from_slice(&e.perm.bits().to_le_bytes());
            value.extend_from_slice(&e.id.to_le_bytes());
        }
        value
    }

    /// `acl_get_fd()`
    pub fn get_fd(fd: BorrowedFd<'_>) -> Result<Self> {
        match fgetxattr_malloc(fd, XATTR_ACCESS) {
            Ok(value) => Self::from_xattr(&value),
            Err(Errno::ENODATA) => Ok(Self::from_mode(fstat(fd)?.st_mode)),
            Err(e) => Err(e),
        }
    }

    /// `acl_set_fd()`
    pub fn set_fd(&self, fd: BorrowedFd<'_>) -> Result {
        let value = self.to_xattr();
        // SAFETY: the name is NUL-terminated and the value is passed with its size.
        Errno::result(unsafe {
            let name = c"system.posix_acl_access".as_ptr();
            libc::fsetxattr(fd.as_raw_fd(), name, value.as_ptr().cast(), value.len(), 0)
        })
        .map(drop)
    }

    /// Entries for particular users and groups require a mask. Unless there is one, adds one that does
    /// not take anything away.
    pub fn calc_mask_if_needed(&mut self) -> bool {
        let has = |tags: &[AclTag]| self.entries.iter().any(|e| tags.contains(&e.tag));
        if has(&[AclTag::Mask]) || !has(&[AclTag::User, AclTag::Group]) {
            return false;
        }
        let limited = [AclTag::User, AclTag::GroupObj, AclTag::Group];
        let perm = self
            .entries
            .iter()
            .filter(|e| limited.contains(&e.tag))
            .map(|e| e.perm)
            .collect();
        self.entries.push(AclEntry {
            tag: AclTag::Mask,
            perm,
            id: UNDEFINED_ID,
        });
        true
    }
}

/// Which of the two lists of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AclType {
    Access,
    /// What new files in a directory get.
    Default,
}

impl AclType {
    fn xattr(self) -> &'static str {
        match self {
            Self::Access => XATTR_ACCESS,
            Self::Default => "system.posix_acl_default",
        }
    }
}

pub fn inode_type_can_acl(mode: libc::mode_t) -> bool {
    mode & libc::S_IFMT != libc::S_IFLNK
}

/// `getpwnam()` or `getgrnam()`, or a number.
fn acl_id(s: &str, lookup: impl FnOnce(&str) -> nix::Result<Option<u32>>) -> Result<u32> {
    match s.parse() {
        Ok(id) => Ok(id),
        Err(_) => lookup(s).unwrap_or(None).ok_or(Errno::EINVAL),
    }
}

impl AclEntry {
    /// `tag:qualifier:permissions`, where the first letter of the tag is sufficient.
    fn from_text(s: &str) -> Result<Self> {
        let (tag, rest) = s.trim_start().split_once(':').ok_or(Errno::EINVAL)?;
        let is = |name: &str| tag == name || tag == &name[..1];
        let (user, group, mask, other) = (is("user"), is("group"), is("mask"), is("other"));

        let (tag, id, perms) = if user || group {
            let (qualifier, perms) = rest.split_once(':').ok_or(Errno::EINVAL)?;
            match (qualifier, user) {
                ("", true) => (AclTag::UserObj, UNDEFINED_ID, perms),
                ("", false) => (AclTag::GroupObj, UNDEFINED_ID, perms),
                (name, true) => {
                    let lookup =
                        |n: &str| Ok(nix::unistd::User::from_name(n)?.map(|u| u.uid.as_raw()));
                    (AclTag::User, acl_id(name, lookup)?, perms)
                }
                (name, false) => {
                    let lookup =
                        |n: &str| Ok(nix::unistd::Group::from_name(n)?.map(|g| g.gid.as_raw()));
                    (AclTag::Group, acl_id(name, lookup)?, perms)
                }
            }
        } else if mask || other {
            // The qualifier is always empty here, and may be left out.
            let perms = rest.strip_prefix(':').unwrap_or(rest);
            (
                if mask { AclTag::Mask } else { AclTag::Other },
                UNDEFINED_ID,
                perms,
            )
        } else {
            return Err(Errno::EINVAL);
        };

        let mut perm = AclPerm::empty();
        let perms = perms.trim();
        if !(1..=3).contains(&perms.len()) {
            return Err(Errno::EINVAL);
        }
        for c in perms.bytes() {
            let p = match c {
                b'r' => AclPerm::READ,
                b'w' => AclPerm::WRITE,
                b'x' => AclPerm::EXECUTE,
                b'-' => continue,
                _ => return Err(Errno::EINVAL),
            };
            if perm.contains(p) {
                return Err(Errno::EINVAL);
            }
            perm |= p;
        }
        Ok(Self { tag, perm, id })
    }

    /// For which there can be only one entry in a list.
    fn same_subject(&self, other: &Self) -> bool {
        self.tag == other.tag
            && (!matches!(self.tag, AclTag::User | AclTag::Group) || self.id == other.id)
    }
}

impl Acl {
    /// `acl_from_text()`
    pub fn from_text(s: &str) -> Result<Self> {
        Ok(Self {
            entries: s
                .split(',')
                .map(AclEntry::from_text)
                .collect::<Result<_>>()?,
        })
    }

    /// `acl_to_any_text()` with commas and `TEXT_ABBREVIATE`
    pub fn to_text(&self) -> String {
        let mut entries = self.entries.clone();
        entries.sort_by_key(|e| (e.tag, e.id));
        let entry = |e: &AclEntry| {
            let (tag, name) = match e.tag {
                AclTag::UserObj => ("u", String::new()),
                AclTag::User => ("u", crate::user_util::uid_to_name(e.id)),
                AclTag::GroupObj => ("g", String::new()),
                AclTag::Group => ("g", gid_to_name(e.id)),
                AclTag::Mask => ("m", String::new()),
                AclTag::Other => ("o", String::new()),
            };
            let perm = |p, c| if e.perm.contains(p) { c } else { '-' };
            format!(
                "{tag}:{name}:{}{}{}",
                perm(AclPerm::READ, 'r'),
                perm(AclPerm::WRITE, 'w'),
                perm(AclPerm::EXECUTE, 'x')
            )
        };
        entries.iter().map(entry).collect::<Vec<_>>().join(",")
    }

    /// `acl_get_file()`, for a descriptor that can also be opened with `O_PATH`.
    pub fn get_at(fd: BorrowedFd<'_>, type_: AclType) -> Result<Self> {
        match getxattr_at_malloc(fd, "", type_.xattr(), libc::AT_EMPTY_PATH) {
            Ok(value) => Self::from_xattr(&value),
            Err(Errno::ENODATA) => {
                let mode = fstat(fd)?.st_mode;
                match type_ {
                    AclType::Access => Ok(Self::from_mode(mode)),
                    AclType::Default if mode & libc::S_IFMT == libc::S_IFDIR => Ok(Self {
                        entries: Vec::new(),
                    }),
                    AclType::Default => Err(Errno::EACCES),
                }
            }
            Err(e) => Err(e),
        }
    }

    /// `acl_set_file()`, for the same kind of descriptor.
    pub fn set_at(&self, fd: BorrowedFd<'_>, type_: AclType) -> Result {
        xsetxattr_full(
            fd,
            "",
            libc::AT_EMPTY_PATH,
            type_.xattr(),
            &self.to_xattr(),
            0,
        )
    }

    /// Adds the entries that every list has to have, from the mode of the file.
    pub fn add_base_if_needed(&mut self, mode: libc::mode_t) {
        for e in Self::from_mode(mode).entries {
            if !self.entries.iter().any(|o| o.tag == e.tag) {
                self.entries.push(e);
            }
        }
    }
}

/// What `parse_acl()` finds, each `None` if there are no entries of the kind.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ParsedAcl {
    pub access: Option<Acl>,
    /// Entries with an uppercase X: the execute bit is only for what is executable already, which
    /// has to be decided for each file, and also the mask only after that.
    pub access_exec: Option<Acl>,
    pub default: Option<Acl>,
}

pub fn parse_acl(text: &str, want_mask: bool) -> Result<ParsedAcl> {
    let (mut a, mut e, mut d) = (Vec::new(), Vec::new(), Vec::new());
    for entry in text.split(',').filter(|e| !e.is_empty()) {
        let parts: Vec<&str> = entry.split(':').collect();
        let (list, parts) = match parts.as_slice() {
            ["default" | "d", rest @ ..] if rest.len() == 3 => (&mut d, rest),
            [_, _, perms] => (
                if perms.contains('X') { &mut e } else { &mut a },
                parts.as_slice(),
            ),
            _ => return Err(Errno::EINVAL),
        };
        list.push(format!(
            "{}:{}:{}",
            parts[0],
            parts[1],
            parts[2].replace('X', "x")
        ));
    }

    let acl = |l: &[String], want_mask| -> Result<Option<Acl>> {
        if l.is_empty() {
            return Ok(None);
        }
        let mut acl = Acl::from_text(&l.join(","))?;
        if want_mask {
            acl.calc_mask_if_needed();
        }
        Ok(Some(acl))
    };
    Ok(ParsedAcl {
        access: acl(&a, want_mask)?,
        access_exec: acl(&e, false)?,
        default: acl(&d, want_mask)?,
    })
}

/// The list of the file, with these entries added or replaced.
pub fn acls_for_file(fd: BorrowedFd<'_>, type_: AclType, acl: &Acl) -> Result<Acl> {
    let mut applied = Acl::get_at(fd, type_)?;
    for e in &acl.entries {
        match applied.entries.iter_mut().find(|o| o.same_subject(e)) {
            Some(o) => *o = *e,
            None => applied.entries.push(*e),
        }
    }
    Ok(applied)
}

/// Allows the user something, in addition to what the list says already.
pub fn fd_add_uid_acl_permission(fd: BorrowedFd<'_>, uid: libc::uid_t, mask: AclPerm) -> Result {
    let mut acl = Acl::get_fd(fd)?;
    match acl
        .entries
        .iter_mut()
        .find(|e| e.tag == AclTag::User && e.id == uid)
    {
        Some(e) => e.perm |= mask,
        None => acl.entries.push(AclEntry {
            tag: AclTag::User,
            perm: mask,
            id: uid,
        }),
    }
    acl.calc_mask_if_needed();
    acl.set_fd(fd)
}

/// Whether the list changed. If there are none here, changes the mode instead.
fn change_acl_or_mode(
    fd: BorrowedFd<'_>,
    change: impl FnOnce(&mut Acl),
    change_mode: impl FnOnce(libc::mode_t) -> libc::mode_t,
) -> Result<bool> {
    let r = Acl::get_fd(fd).and_then(|old| {
        let mut acl = old.clone();
        change(&mut acl);
        if acl == old {
            Ok(false)
        } else {
            acl.set_fd(fd).map(|()| true)
        }
    });
    match r {
        Err(e) if errno_is_not_supported(e) => {}
        r => return r,
    }

    let mode = fstat(fd)?.st_mode & 0o7777;
    let new_mode = change_mode(mode);
    if new_mode == mode {
        return Ok(false);
    }
    fchmod(fd, Mode::from_bits_truncate(new_mode)).map(|()| true)
}

/// Drops the permission to write for everybody. Entries that the mask limits are left alone.
pub fn fd_acl_make_read_only(fd: BorrowedFd<'_>) -> Result<bool> {
    let drop_write = |acl: &mut Acl| {
        for e in &mut acl.entries {
            if matches!(e.tag, AclTag::UserObj | AclTag::Mask | AclTag::Other) {
                e.perm -= AclPerm::WRITE;
            }
        }
    };
    change_acl_or_mode(fd, drop_write, |mode| {
        if mode & 0o222 == 0 {
            mode
        } else {
            mode & 0o555
        }
    })
}

/// Allows the owner to write, and only the owner: this is not the inverse of [`fd_acl_make_read_only`].
pub fn fd_acl_make_writable(fd: BorrowedFd<'_>) -> Result<bool> {
    let allow_owner = |acl: &mut Acl| {
        if let Some(e) = acl.entries.iter_mut().find(|e| e.tag == AclTag::UserObj) {
            e.perm |= AclPerm::WRITE;
        }
    };
    change_acl_or_mode(fd, allow_owner, |mode| mode | 0o200)
}

/// Gives `uids` access to a device node, and takes it from all other users that are listed. The descriptor can be
/// one opened with O_PATH.
pub fn devnode_acl(fd: BorrowedFd<'_>, uids: &[libc::uid_t]) -> Result {
    let mut acl = Acl::get_at(fd, AclType::Access)?;
    let old = acl.clone();

    let rw = AclPerm::READ | AclPerm::WRITE;
    acl.entries
        .retain(|e| e.tag != AclTag::User || uids.contains(&e.id));
    for e in acl.entries.iter_mut().filter(|e| e.tag == AclTag::User) {
        e.perm |= rw;
    }
    for uid in uids {
        // Root has access anyway.
        if *uid != 0
            && !acl
                .entries
                .iter()
                .any(|e| e.tag == AclTag::User && e.id == *uid)
        {
            acl.entries.push(AclEntry {
                tag: AclTag::User,
                perm: rw,
                id: *uid,
            });
        }
    }
    if acl == old {
        return Ok(());
    }

    // As acl_calc_mask() does: always there, and what the entries need now.
    let limited = [AclTag::User, AclTag::GroupObj, AclTag::Group];
    let perm = acl
        .entries
        .iter()
        .filter(|e| limited.contains(&e.tag))
        .map(|e| e.perm)
        .collect();
    acl.entries.retain(|e| e.tag != AclTag::Mask);
    acl.entries.push(AclEntry {
        tag: AclTag::Mask,
        perm,
        id: UNDEFINED_ID,
    });
    acl.set_at(fd, AclType::Access)
}

/// The groups that the default list of a directory names, and whether we are in one of them.
pub fn acl_search_groups(path: &str) -> Result<(bool, Vec<String>)> {
    let acl = match getxattr_malloc(path, "system.posix_acl_default") {
        Ok(value) => Acl::from_xattr(&value)?,
        Err(Errno::ENODATA) if std::path::Path::new(path).is_dir() => Acl {
            entries: Vec::new(),
        },
        Err(Errno::ENODATA) => return Err(Errno::EACCES),
        Err(e) => return Err(e),
    };
    let gids: Vec<_> = acl
        .entries
        .iter()
        .filter(|e| e.tag == AclTag::Group)
        .map(|e| e.id)
        .collect();
    let member = gids.iter().any(|g| in_gid(*g) == Ok(true));
    Ok((member, gids.into_iter().map(gid_to_name).collect()))
}

#[cfg(test)]
#[path = "tests/acl_util.rs"]
mod tests;
