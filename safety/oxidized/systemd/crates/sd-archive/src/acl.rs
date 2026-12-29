//! `archive_acl.c`: the ACLs of an entry, and the text in which pax headers have them.

use std::collections::HashMap;

use crate::charset::Charset;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AclType {
    Access,
    Default,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AclTag {
    UserObj,
    User,
    GroupObj,
    Group,
    Mask,
    Other,
}

/// The three bits of a mode.
pub type Permset = u8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AclEntry {
    pub tag: AclTag,
    pub permset: Permset,
    /// Of the user or group, -1 if there is only a name.
    pub id: i32,
}

/// What [`Acl::parse`] makes of a text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Parsed {
    All,
    /// Something is wrong with it, and left out.
    Some,
    /// It does not go together with those that are there already, or there are too many.
    Refused,
}

/// More than any file system can store.
const ENTRIES_MAX: usize = 1 << 16;

/// The entries for the owner, the group and others are not here, but in the mode of the archive's entry.
#[derive(Clone, Debug, Default)]
pub struct Acl {
    entries: Vec<(AclType, AclEntry)>,
    /// Where the entry for somebody is, since a second one replaces it.
    index: HashMap<(AclType, AclTag, i32), usize>,
    /// Nobody asks for those of NFSv4, but they exclude the others.
    nfs4: bool,
}

#[derive(Clone, Copy)]
struct Fields<'a> {
    text: &'a [u8],
    at: usize,
}

impl<'a> Fields<'a> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.at).copied()
    }

    fn skip_while(&mut self, f: impl Fn(u8) -> bool) {
        while self.peek().is_some_and(&f) {
            self.at += 1;
        }
    }

    /// `next_field()`: a field without the white space around it, and what separates it from the next one.
    fn next(&mut self) -> (&'a [u8], u8) {
        self.skip_while(|c| matches!(c, b' ' | b'\t' | b'\n'));
        let start = self.at;
        self.skip_while(|c| !matches!(c, b' ' | b'\t' | b'\n' | b',' | b':' | b'#'));
        let field = &self.text[start..self.at];
        self.skip_while(|c| !matches!(c, b',' | b':' | b'\n' | b'#'));
        if self.peek() == Some(b'#') {
            self.skip_while(|c| !matches!(c, b',' | b'\n'));
        }
        let separator = self.peek().unwrap_or(0);
        self.at = self.text.len().min(self.at + 1);
        (field, separator)
    }
}

/// `isint()`: `Ok(None)` if it is no number, an error if it is too large.
fn number(field: &[u8]) -> Result<Option<i32>, ()> {
    if field.is_empty() {
        return Ok(None);
    }
    let mut n = 0;
    for c in field {
        if !c.is_ascii_digit() {
            return Ok(None);
        }
        let digit = i32::from(c - b'0');
        if n > i32::MAX / 10 || n == i32::MAX / 10 && digit >= i32::MAX % 10 {
            return Err(());
        }
        n = n * 10 + digit;
    }
    Ok(Some(n))
}

/// `ismode()`, whose result is also changed if it is none.
fn mode(field: &[u8], permset: &mut Permset) -> bool {
    if field.is_empty() {
        return false;
    }
    *permset = 0;
    for c in field {
        *permset |= match c {
            b'r' | b'R' => 4,
            b'w' | b'W' => 2,
            b'x' | b'X' => 1,
            b'-' => 0,
            _ => return false,
        };
    }
    true
}

fn is(field: &[u8], word: &str) -> bool {
    field == &word.as_bytes()[..1] || field == word.as_bytes()
}

/// One entry of the text.
struct Line<'a> {
    fields: [&'a [u8]; 6],
    /// Also of those that there is no room for.
    count: usize,
}

struct Posix<'a> {
    type_: AclType,
    entry: AclEntry,
    name: &'a [u8],
}

impl<'a> Line<'a> {
    fn posix(mut self, want: AclType) -> Option<Posix<'a>> {
        let mut n = 0;
        let mut type_ = want;
        let first = self.fields[0];
        if first == b"d" || first.starts_with(b"default") {
            type_ = AclType::Default;
            // Solaris has "defaultuser::rwx".
            match first.get(7..).filter(|rest| !rest.is_empty()) {
                Some(rest) => self.fields[0] = rest,
                None => n = 1,
            }
        }
        let field = |i: usize| self.fields.get(i).copied().unwrap_or_default();

        let mut id = number(field(n + 1)).ok()?;
        if id.is_none() && self.count > n + 3 {
            id = number(field(n + 3)).ok()?;
        }

        let mut permset = 0;
        let mut solaris = 0;
        let mut name: &[u8] = &[];
        let kind = field(n);
        let tag = if is(kind, "other") || is(kind, "mask") {
            let filled = !field(n + 1).is_empty();
            if self.count == n + 2 && filled && mode(field(n + 1), &mut permset) {
                solaris = 1;
            } else if self.count == n + 3 && filled {
                return None;
            }
            if kind[0] == b'o' {
                AclTag::Other
            } else {
                AclTag::Mask
            }
        } else if is(kind, "user") || is(kind, "group") {
            let somebody = id.is_some() || !field(n + 1).is_empty();
            if somebody {
                name = field(n + 1);
            }
            match (kind[0], somebody) {
                (b'u', false) => AclTag::UserObj,
                (b'u', true) => AclTag::User,
                (_, false) => AclTag::GroupObj,
                (_, true) => AclTag::Group,
            }
        } else {
            return None;
        };

        if permset == 0 && !mode(field(n + 2 - solaris), &mut permset) {
            return None;
        }
        let id = id.unwrap_or(-1);
        let entry = AclEntry { tag, permset, id };
        Some(Posix { type_, entry, name })
    }

    /// The name, which may be empty, if it is a valid entry of an NFSv4 ACL.
    fn nfs4(&self) -> Option<&'a [u8]> {
        let f = &self.fields;
        let (n, name): (_, &[u8]) = match f[0] {
            b"user" | b"group" => {
                number(f[1]).ok()?;
                (1, f[1])
            }
            b"owner@" | b"group@" | b"everyone@" => (0, &[]),
            _ => return None,
        };
        let perms = f[1 + n].iter().all(|c| b"rwxpDdaARWcCos-".contains(c));
        let flags = f[2 + n].iter().all(|c| b"fdinSFI-".contains(c));
        let type_ = matches!(f[3 + n], b"deny" | b"allow" | b"audit" | b"alarm");
        number(f[4 + n]).ok()?;
        (perms && flags && type_).then_some(name)
    }
}

/// Entries of the text, without comments. `None` for one that is empty.
fn lines(text: &[u8]) -> impl Iterator<Item = Option<Line<'_>>> {
    let mut rest = Fields { text, at: 0 };
    std::iter::from_fn(move || {
        loop {
            rest.peek().filter(|c| *c != 0)?;
            let mut line = Line {
                fields: [&[]; 6],
                count: 0,
            };
            let mut comment = false;
            let mut empty = false;
            loop {
                let before = rest;
                let (field, separator) = rest.next();
                if line.count == 0 {
                    let mut start = before;
                    start.skip_while(|c| matches!(c, b' ' | b'\t' | b'\n'));
                    comment = start.peek() == Some(b'#');
                    empty = start.peek().is_none();
                }
                if let Some(f) = line.fields.get_mut(line.count) {
                    *f = field;
                }
                line.count += 1;
                if separator != b':' {
                    break;
                }
            }
            if empty {
                return Some(None);
            }
            if !comment {
                return Some(Some(line));
            }
        }
    })
}

impl Acl {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn has(&self, type_: AclType) -> bool {
        self.entries.iter().any(|e| e.0 == type_)
    }

    /// `archive_acl_add_entry()`. `false` if there is no room.
    #[must_use]
    pub fn add(&mut self, mode: &mut u32, type_: AclType, entry: AclEntry) -> bool {
        let shift = match entry.tag {
            AclTag::UserObj => Some(6),
            AclTag::GroupObj => Some(3),
            AclTag::Other => Some(0),
            _ => None,
        };
        if let (AclType::Access, Some(shift)) = (type_, shift) {
            *mode = *mode & !(7 << shift) | u32::from(entry.permset) << shift;
            return true;
        }
        if self.nfs4 {
            return false;
        }
        // Without an ID nobody can tell whether it is the same one.
        let named = matches!(entry.tag, AclTag::User | AclTag::Group) && entry.id == -1;
        let key = (type_, entry.tag, entry.id);
        if let Some(i) = self.index.get(&key).filter(|_| !named) {
            self.entries[*i].1.permset = entry.permset;
            return true;
        }
        if self.entries.len() >= ENTRIES_MAX {
            return false;
        }
        self.index.insert(key, self.entries.len());
        self.entries.push((type_, entry));
        true
    }

    /// All entries of a type, also those from the mode. `None` if there is nothing but the mode.
    pub fn entries(&self, mode: u32, type_: AclType) -> Option<Vec<AclEntry>> {
        if !self.has(type_) {
            return None;
        }
        let of_mode = |tag, shift: u32| AclEntry {
            tag,
            permset: (mode >> shift & 7) as Permset,
            id: -1,
        };
        let mut l = match type_ {
            AclType::Access => vec![
                of_mode(AclTag::UserObj, 6),
                of_mode(AclTag::GroupObj, 3),
                of_mode(AclTag::Other, 0),
            ],
            AclType::Default => Vec::new(),
        };
        l.extend(self.entries.iter().filter(|e| e.0 == type_).map(|e| e.1));
        Some(l)
    }

    /// `archive_acl_from_text_nl()`. A default ACL may be among the others, each entry with "default:" in front.
    pub fn parse(
        &mut self,
        mode: &mut u32,
        text: &[u8],
        type_: AclType,
        charset: &Charset,
    ) -> Parsed {
        let mut result = Parsed::All;
        for line in lines(text) {
            let Some(p) = line.and_then(|l| l.posix(type_)) else {
                result = Parsed::Some;
                continue;
            };
            if !self.add(mode, p.type_, p.entry) {
                return Parsed::Refused;
            }
            let of_mode = p.type_ == AclType::Access
                && matches!(
                    p.entry.tag,
                    AclTag::UserObj | AclTag::GroupObj | AclTag::Other
                );
            if !of_mode && charset.decode(p.name).is_none() {
                result = Parsed::Some;
            }
        }
        result
    }

    /// The same for NFSv4, whose entries are only checked.
    pub fn parse_nfs4(&mut self, text: &[u8], charset: &Charset) -> Parsed {
        let mut result = Parsed::All;
        for line in lines(text) {
            let Some(name) = line.and_then(|l| l.nfs4()) else {
                result = Parsed::Some;
                continue;
            };
            if !self.entries.is_empty() {
                return Parsed::Refused;
            }
            self.nfs4 = true;
            if charset.decode(name).is_none() {
                result = Parsed::Some;
            }
        }
        result
    }

    /// `archive_acl_to_text_l()` in the style of star, with commas and IDs.
    pub fn to_text(&self, mode: u32, type_: AclType) -> String {
        let mut l = Vec::new();
        for e in self.entries(mode, type_).unwrap_or_default() {
            let id = e.id.max(0);
            let who = match e.tag {
                AclTag::UserObj => "user:".into(),
                AclTag::User => format!("user:{id}"),
                AclTag::GroupObj => "group:".into(),
                AclTag::Group => format!("group:{id}"),
                AclTag::Mask => "mask:".into(),
                AclTag::Other => "other:".into(),
            };
            let bit = |n: u8, c: char| if e.permset & n != 0 { c } else { '-' };
            l.push(format!(
                "{who}:{}{}{}",
                bit(4, 'r'),
                bit(2, 'w'),
                bit(1, 'x')
            ));
        }
        l.join(",")
    }
}

#[cfg(test)]
#[path = "tests/acl.rs"]
mod tests;
