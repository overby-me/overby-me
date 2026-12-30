//! `src/shared/acl-util.c`: access control lists. These are read and written in the format of the
//! extended attribute, without libacl. What it does in between, above all with lists that are written as text, is taken from its
//! acl_from_text.c, __acl_to_any_text.c, __acl_from_xattr.c and libmisc/, which are LGPL-2.1-or-later as well.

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
            let id = match tag {
                AclTag::User | AclTag::Group => u32::from_le_bytes([e[4], e[5], e[6], e[7]]),
                _ => UNDEFINED_ID,
            };
            Ok(AclEntry {
                tag,
                // If there are any that we do not know, the kernel decides about them when they are written.
                perm: AclPerm::from_bits_retain(u16::from_le_bytes([e[2], e[3]])),
                id,
            })
        });
        let mut acl = Self {
            entries: entries.collect::<Result<_>>()?,
        };
        acl.sort();
        Ok(acl)
    }

    fn sort(&mut self) {
        self.entries.sort_by_key(|e| (e.tag, e.id));
    }

    /// The kernel insists on the order.
    fn to_xattr(&self) -> Vec<u8> {
        let mut sorted = self.clone();
        sorted.sort();
        let mut value = XATTR_VERSION.to_le_bytes().to_vec();
        for e in sorted.entries {
            value.extend_from_slice(&(e.tag as u16).to_le_bytes());
            value.extend_from_slice(&e.perm.bits().to_le_bytes());
            value.extend_from_slice(&e.id.to_le_bytes());
        }
        value
    }

    /// `acl_get_fd()`
    pub fn get_fd(fd: BorrowedFd<'_>) -> Result<Self> {
        match fgetxattr_malloc(fd, XATTR_ACCESS) {
            Ok(value) if !value.is_empty() => Self::from_xattr(&value),
            Ok(_) | Err(Errno::ENODATA) => Ok(Self::from_mode(fstat(fd)?.st_mode)),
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
        self.calc_mask();
        true
    }

    /// `acl_calc_mask()`: a mask that does not take anything away, instead of the one that is there.
    pub fn calc_mask(&mut self) {
        let limited = [AclTag::User, AclTag::GroupObj, AclTag::Group];
        let perm = self
            .entries
            .iter()
            .filter(|e| limited.contains(&e.tag))
            .map(|e| e.perm)
            .collect();
        self.entries.retain(|e| e.tag != AclTag::Mask);
        self.entries.push(AclEntry {
            tag: AclTag::Mask,
            perm,
            id: UNDEFINED_ID,
        });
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

/// `strtoul()` with base 0, for all of the text. C wraps around if there is a minus sign.
fn parse_c_unsigned(s: &[u8]) -> Option<u64> {
    let s = s.trim_ascii_start();
    let s = s.strip_prefix(b"\x0b").unwrap_or(s);
    let (negative, s) = match s {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, s),
    };
    let (base, digits) = match s {
        [b'0', b'x' | b'X', rest @ ..] if !rest.is_empty() => (16, rest),
        [b'0', rest @ ..] if !rest.is_empty() => (8, rest),
        _ => (10, s),
    };
    if digits.is_empty() {
        return None;
    }
    let mut n = 0u64;
    for c in digits {
        let digit = (*c as char).to_digit(base)?;
        // It stops at the largest number.
        n = n
            .checked_mul(base.into())
            .and_then(|n| n.checked_add(digit.into()))
            .unwrap_or(u64::MAX);
    }
    Some(if negative && n != u64::MAX {
        n.wrapping_neg()
    } else {
        n
    })
}

/// `get_id()`: small negative numbers are those of 16 bits, such as -2 for 65534.
fn parse_id(s: &[u8]) -> Option<u32> {
    let is_space = |b: &u8| b.is_ascii_whitespace() || *b == 0x0b;
    let s = &s[s.iter().take_while(|b| is_space(b)).count()..];
    let id = match s {
        [b'-', rest @ ..] => {
            let n = parse_c_unsigned(rest)?;
            if n > 0x7fff {
                return None;
            }
            n.wrapping_neg() & 0xffff
        }
        _ => parse_c_unsigned(s)?,
    };
    u32::try_from(id).ok().filter(|id| *id != UNDEFINED_ID)
}

/// What the text says about colons and the like in names.
fn quote(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            ':' | ',' | ' ' | '\t' | '\n' | '\r' => out.push_str(&format!("\\{:03o}", c as u32)),
            '\\' => out.push_str("\\\\"),
            _ => out.push(c),
        }
    }
    out
}

/// The contrary. What is after a NUL does not count.
fn unquote(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut rest = s;
    while let [c, tail @ ..] = rest {
        rest = tail;
        match (c, tail) {
            (b'\\', [a @ b'0'..=b'7', b @ b'0'..=b'7', c @ b'0'..=b'7', tail @ ..]) => {
                let octal = [a, b, c].iter().fold(0u8, |n, d| (n << 3) | (**d - b'0'));
                out.push(octal);
                rest = tail;
            }
            (b'\\', [b'\\', tail @ ..]) => {
                out.push(b'\\');
                rest = tail;
            }
            _ => out.push(*c),
        }
    }
    if let Some(end) = out.iter().position(|c| *c == 0) {
        out.truncate(end);
    }
    out
}

/// A list as text, from the front. There is a NUL after the end, as in C.
struct Text<'a>(&'a [u8]);

impl<'a> Text<'a> {
    fn peek(&self) -> u8 {
        self.0.first().copied().unwrap_or(0)
    }

    fn skip(&mut self, n: usize) -> &'a [u8] {
        let (skipped, rest) = self.0.split_at(n);
        self.0 = rest;
        skipped
    }

    fn skip_if(&mut self, c: u8) {
        if self.peek() == c {
            self.skip(1);
        }
    }

    /// Whitespace, and a comment after it up to the end of its line
    fn skip_space(&mut self) {
        let n = |s: &[u8], f: fn(u8) -> bool| s.iter().take_while(|c| f(**c)).count();
        self.skip(n(self.0, |c| matches!(c, b' ' | b'\t' | b'\n' | b'\r')));
        if self.peek() == b'#' {
            self.skip(n(self.0, |c| c != b'\n'));
        }
    }

    /// The name of a tag or its first letter, and a colon if there is one.
    fn skip_tag(&mut self, name: &str) {
        let n = if self.0.starts_with(name.as_bytes()) {
            name.len()
        } else {
            1
        };
        self.skip(n);
        self.skip_space();
        self.skip_if(b':');
    }

    /// A user or a group, unless it is empty.
    fn qualifier(&mut self) -> Option<Vec<u8>> {
        let mut end = Text(self.0);
        end.skip_space();
        let is_end = |c: &u8| matches!(c, b'\r' | b'\n' | b':' | b',');
        let more = end.0.iter().position(is_end).unwrap_or(end.0.len());
        let token = self.skip(self.0.len() - end.0.len() + more);
        self.skip_if(b':');
        (!token.is_empty()).then(|| unquote(token))
    }

    fn permissions(&mut self) -> Result<AclPerm> {
        let mut perm = AclPerm::empty();
        for i in 0..3 {
            let p = match self.peek() {
                b'r' => AclPerm::READ,
                b'w' => AclPerm::WRITE,
                b'x' => AclPerm::EXECUTE,
                b'-' => AclPerm::empty(),
                _ if i == 0 => return Err(Errno::EINVAL),
                _ => break,
            };
            if !p.is_empty() && perm.contains(p) {
                return Err(Errno::EINVAL);
            }
            perm |= p;
            self.skip(1);
        }
        Ok(perm)
    }

    /// `parse_acl_entry()`
    fn entry(&mut self) -> Result<AclEntry> {
        self.skip_space();
        let (tag, id) = match self.peek() {
            b'u' => {
                self.skip_tag("user");
                match self.qualifier() {
                    Some(name) => {
                        let lookup =
                            |n: &str| Ok(nix::unistd::User::from_name(n)?.map(|u| u.uid.as_raw()));
                        (AclTag::User, acl_id(&name, lookup)?)
                    }
                    None => (AclTag::UserObj, UNDEFINED_ID),
                }
            }
            b'g' => {
                self.skip_tag("group");
                match self.qualifier() {
                    Some(name) => {
                        let lookup =
                            |n: &str| Ok(nix::unistd::Group::from_name(n)?.map(|g| g.gid.as_raw()));
                        (AclTag::Group, acl_id(&name, lookup)?)
                    }
                    None => (AclTag::GroupObj, UNDEFINED_ID),
                }
            }
            tag @ (b'm' | b'o') => {
                let (tag, name) = if tag == b'm' {
                    (AclTag::Mask, "mask")
                } else {
                    (AclTag::Other, "other")
                };
                self.skip_tag(name);
                // The empty qualifier may be left out.
                self.skip_space();
                self.skip_if(b':');
                (tag, UNDEFINED_ID)
            }
            _ => return Err(Errno::EINVAL),
        };
        Ok(AclEntry {
            tag,
            perm: self.permissions()?,
            id,
        })
    }
}

/// A number, or a name.
fn acl_id(name: &[u8], lookup: impl FnOnce(&str) -> nix::Result<Option<u32>>) -> Result<u32> {
    if let Some(id) = parse_id(name) {
        return Ok(id);
    }
    let name = std::str::from_utf8(name).map_err(|_e| Errno::EINVAL)?;
    lookup(name)?.ok_or(Errno::EINVAL)
}

impl AclEntry {
    /// For which there can be only one entry in a list.
    fn same_subject(&self, other: &Self) -> bool {
        self.tag == other.tag
            && (!matches!(self.tag, AclTag::User | AclTag::Group) || self.id == other.id)
    }
}

impl Acl {
    /// `acl_from_text()`
    pub fn from_text(s: &str) -> Result<Self> {
        let mut text = Text(s.as_bytes());
        let mut acl = Self {
            entries: Vec::new(),
        };
        while text.peek() != 0 {
            acl.entries.push(text.entry()?);
            text.skip_space();
            if text.peek() == b',' {
                text.skip(1);
                text.skip_space();
            }
        }
        acl.sort();
        Ok(acl)
    }

    /// `acl_to_any_text()` with commas and `TEXT_ABBREVIATE`
    pub fn to_text(&self) -> String {
        let user = |uid| nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid));
        let group = |gid| nix::unistd::Group::from_gid(nix::unistd::Gid::from_raw(gid));
        let name =
            |name: Option<String>, id: u32| name.map_or_else(|| id.to_string(), |n| quote(&n));
        let entry = |e: &AclEntry| {
            let (tag, name) = match e.tag {
                AclTag::UserObj => ("u", String::new()),
                AclTag::User => ("u", name(user(e.id).ok().flatten().map(|u| u.name), e.id)),
                AclTag::GroupObj => ("g", String::new()),
                AclTag::Group => ("g", name(group(e.id).ok().flatten().map(|g| g.name), e.id)),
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
        let mut sorted = self.clone();
        sorted.sort();
        let entries: Vec<_> = sorted.entries.iter().map(entry).collect();
        entries.join(",")
    }

    /// `acl_get_file()`, for a descriptor that can also be opened with `O_PATH`.
    pub fn get_at(fd: BorrowedFd<'_>, type_: AclType) -> Result<Self> {
        match getxattr_at_malloc(fd, "", type_.xattr(), libc::AT_EMPTY_PATH) {
            Ok(value) if !value.is_empty() => Self::from_xattr(&value),
            Ok(_) | Err(Errno::ENODATA) => {
                let mode = fstat(fd)?.st_mode;
                match type_ {
                    _ if mode & libc::S_IFMT == libc::S_IFLNK => Err(Errno::EOPNOTSUPP),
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

    acl.calc_mask();
    acl.set_at(fd, AclType::Access)
}

/// The groups that the default list of a directory names, and whether we are in one of them.
pub fn acl_search_groups(path: &str) -> Result<(bool, Vec<String>)> {
    let acl = match getxattr_malloc(path, "system.posix_acl_default") {
        Ok(value) if !value.is_empty() => Acl::from_xattr(&value)?,
        Ok(_) | Err(Errno::ENODATA) if std::path::Path::new(path).is_dir() => Acl {
            entries: Vec::new(),
        },
        Ok(_) | Err(Errno::ENODATA) => return Err(Errno::EACCES),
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

#[cfg(test)]
#[path = "tests/acl_oracle.rs"]
mod oracle;
