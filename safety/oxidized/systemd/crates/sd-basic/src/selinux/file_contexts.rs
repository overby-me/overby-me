//! `label_file.c`: which label the policy has for a file, by its path and type.
//!
//! The specifications are in a tree of the first three directories of their paths, and only those on the way to a file are tried. This
//! decides which one wins, too: one without wildcards, but only in the last node, before the last one with wildcards that matches.

use std::borrow::Cow;
use std::fs::File;
use std::io::{BufReader, Read, Seek};
use std::sync::OnceLock;

use nix::sys::stat::{fstat, stat};

use super::io;
use crate::pcre2_util::Pattern;
use crate::{Errno, Result};

const MAGIC_COMPILED_FCONTEXT: u32 = 0xf97c_ff8a;
const COMPILED_FCONTEXT_TREE_LAYOUT: u32 = 6;

const NODE_MAX_DEPTH: usize = 3;
/// Of nodes in a compiled file, which may come from anywhere.
const COMPILED_MAX_DEPTH: usize = 32;
const REGEX_MAX: usize = 4096;

const NO_LABEL: &[u8] = b"<<none>>";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Kind {
    All,
    Dir,
    Chr,
    Blk,
    Sock,
    Fifo,
    Lnk,
    Reg,
}

impl Kind {
    const ALL: [Self; 8] = [
        Self::All,
        Self::Dir,
        Self::Chr,
        Self::Blk,
        Self::Sock,
        Self::Fifo,
        Self::Lnk,
        Self::Reg,
    ];

    fn from_text(s: &[u8]) -> Option<Self> {
        Some(match s {
            b"-b" => Self::Blk,
            b"-c" => Self::Chr,
            b"-d" => Self::Dir,
            b"-p" => Self::Fifo,
            b"-l" => Self::Lnk,
            b"-s" => Self::Sock,
            b"--" => Self::Reg,
            _ => return None,
        })
    }

    fn from_mode(mode: libc::mode_t) -> Self {
        match mode & libc::S_IFMT {
            libc::S_IFBLK => Self::Blk,
            libc::S_IFCHR => Self::Chr,
            libc::S_IFDIR => Self::Dir,
            libc::S_IFIFO => Self::Fifo,
            libc::S_IFLNK => Self::Lnk,
            libc::S_IFSOCK => Self::Sock,
            libc::S_IFREG => Self::Reg,
            _ => Self::All,
        }
    }

    fn matches(self, wanted: Self) -> bool {
        self == Self::All || wanted == Self::All || self == wanted
    }
}

/// A part of [`FileContexts::text`]
#[derive(Clone, Copy, Debug)]
struct Text {
    start: u32,
    len: u32,
}

#[derive(Debug)]
struct Literal {
    path: Text,
    context: Text,
    kind: Kind,
    input: u8,
}

#[derive(Debug)]
struct Regex {
    pattern: Text,
    /// Whatever it matches starts with this.
    prefix: Text,
    context: Text,
    line: u32,
    kind: Kind,
    input: u8,
    /// `None` if it is invalid.
    compiled: OnceLock<Option<Box<Pattern>>>,
}

#[derive(Debug)]
struct Node {
    stem: Text,
    parent: Option<usize>,
    /// In the order of their stems
    children: Vec<usize>,
    literals: Vec<Literal>,
    regexes: Vec<Regex>,
}

impl Node {
    fn new(stem: Text, parent: Option<usize>) -> Self {
        Self {
            stem,
            parent,
            children: Vec::new(),
            literals: Vec::new(),
            regexes: Vec::new(),
        }
    }
}

type Substitution = (Box<[u8]>, Box<[u8]>);

/// The specifications of a policy, `selabel_open(SELABEL_CTX_FILE)`.
#[derive(Debug)]
pub struct FileContexts {
    text: Vec<u8>,
    /// The first one is the root.
    nodes: Vec<Node>,
    dist_subs: Vec<Substitution>,
    subs: Vec<Substitution>,
}

/// isspace() in the C locale
fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t'..=b'\r')
}

fn until_nul(s: &[u8]) -> &[u8] {
    s.split(|c| *c == 0).next().unwrap_or_default()
}

fn is_meta(c: u8) -> bool {
    matches!(
        c,
        b'.' | b'^' | b'$' | b'?' | b'*' | b'+' | b'|' | b'[' | b'(' | b'{' | b']' | b')' | b'}'
    )
}

/// What the characters before the first wildcard stand for, and how many they are, all if there is none.
fn literal_prefix(regex: &[u8]) -> (Cow<'_, [u8]>, usize) {
    let end = regex
        .iter()
        .position(|c| is_meta(*c) || *c == b'\\')
        .unwrap_or(regex.len());
    if regex.get(end) != Some(&b'\\') {
        return (Cow::Borrowed(&regex[..end]), end);
    }
    let mut out = regex[..end].to_vec();
    let mut at = end;
    while let Some(c) = regex.get(at) {
        match c {
            c if is_meta(*c) => break,
            b'\\' => match regex.get(at + 1) {
                Some(c) if is_meta(*c) || b"-_,".contains(c) => {
                    out.push(*c);
                    at += 2;
                }
                _ => break,
            },
            c => {
                out.push(*c);
                at += 1;
            }
        }
    }
    (Cow::Owned(out), at)
}

/// `regex_simplify()`: `None` if there is a wildcard.
fn simplify(regex: &[u8]) -> Option<Cow<'_, [u8]>> {
    let (text, n) = literal_prefix(regex);
    (n == regex.len()).then_some(text)
}

/// Whether what comes first in the pattern has to come first in what it matches. False if in doubt.
fn starts_with_its_prefix(regex: &[u8]) -> bool {
    let mut depth = 0_usize;
    let mut chars = regex.iter().enumerate();
    while let Some((at, c)) = chars.next() {
        match c {
            b'\\' => match chars.next() {
                Some((_, b'Q')) | None => return false,
                Some(_) => {}
            },
            b'[' => {
                // A bracket that comes first belongs to the class.
                let rest = &regex[at + 1..];
                let skip = 1 + usize::from(rest.first() == Some(&b'^'));
                if rest.contains(&b'\\') || rest.windows(2).any(|w| w == b"[:") {
                    return false;
                }
                let Some(end) = rest
                    .get(skip..)
                    .and_then(|r| r.iter().position(|c| *c == b']'))
                else {
                    return false;
                };
                chars.nth(skip + end);
            }
            b'(' => {
                let rest = &regex[at + 1..];
                if rest.starts_with(b"*") || (rest.starts_with(b"?") && !rest.starts_with(b"?:")) {
                    return false;
                }
                depth += 1;
            }
            b')' => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return false,
            },
            b'|' if depth == 0 => return false,
            _ => {}
        }
    }
    depth == 0
}

/// The fields of a line, at most three
fn fields(line: &[u8]) -> Result<([&[u8]; 3], usize)> {
    let line = until_nul(line);
    let start = line.iter().position(|c| !is_space(*c));
    let mut rest = start.map_or(&b""[..], |n| &line[n..]);
    let (mut fields, mut n_fields) = ([&b""[..]; 3], 0);
    if rest.first() == Some(&b'#') {
        return Ok((fields, 0));
    }
    while n_fields < fields.len() && !rest.is_empty() {
        let end = rest.iter().position(|c| is_space(*c)).unwrap_or(rest.len());
        let (field, r) = rest.split_at(end);
        if !field.is_ascii() || field.len() >= usize::from(u16::MAX) {
            return Err(Errno::EINVAL);
        }
        fields[n_fields] = field;
        n_fields += 1;
        let n = r.iter().position(|c| !is_space(*c)).unwrap_or(r.len());
        rest = &r[n..];
    }
    Ok((fields, n_fields))
}

/// `selabel_subs_init()`: the last one first.
fn read_substitutions(path: &str) -> Result<Vec<Substitution>> {
    let contents = match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        r => io(r)?,
    };
    let mut subs = Vec::new();
    // The library reads at most that much of a line at once, and takes the rest for another line.
    for line in contents
        .split_inclusive(|c| *c == b'\n')
        .flat_map(|l| l.chunks(1023))
    {
        let mut words = until_nul(line)
            .split(|c| is_space(*c))
            .filter(|w| !w.is_empty());
        if let (Some(src), Some(dst)) = (words.next(), words.next())
            && src[0] != b'#'
        {
            subs.push((src.into(), dst.into()));
        }
    }
    subs.reverse();
    Ok(subs)
}

fn substitute(subs: &[Substitution], path: &[u8]) -> Option<Vec<u8>> {
    subs.iter().find_map(|(src, dst)| {
        let rest = path.strip_prefix(&src[..])?;
        match rest.first() {
            None => Some(dst.to_vec()),
            Some(b'/') if **dst == *b"/" => Some([dst, &rest[1..]].concat()),
            Some(b'/') => Some([dst, rest].concat()),
            Some(_) => None,
        }
    })
}

/// A compiled file. Everything in it has a length, and none may be larger than what is left.
struct Compiled<'a> {
    file: BufReader<&'a File>,
    left: u64,
    contexts: Vec<Text>,
    input: u8,
}

impl Compiled<'_> {
    fn take(&mut self, n: u64) -> Result {
        self.left = self.left.checked_sub(n).ok_or(Errno::EINVAL)?;
        Ok(())
    }

    fn number<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N as u64)?;
        let mut buf = [0; N];
        io(self.file.read_exact(&mut buf))?;
        Ok(buf)
    }

    fn u32(&mut self) -> Result<u32> {
        self.number().map(u32::from_be_bytes)
    }

    fn u16(&mut self) -> Result<u16> {
        self.number().map(u16::from_be_bytes)
    }

    /// How many things of at least this size follow
    fn count(&mut self, size: u64) -> Result<u32> {
        let n = self.u32()?;
        if n == u32::MAX || u64::from(n) * size > self.left {
            return Err(Errno::EINVAL);
        }
        Ok(n)
    }

    fn skip(&mut self, n: u32) -> Result {
        self.take(n.into())?;
        io(self.file.seek_relative(n.into()))?;
        Ok(())
    }

    fn bytes(&mut self, n: u16) -> Result<Vec<u8>> {
        self.take(n.into())?;
        let mut buf = vec![0; n.into()];
        io(self.file.read_exact(&mut buf))?;
        Ok(buf)
    }

    /// A string that is not empty, with a zero at its end that counts
    fn string(&mut self, n: u16) -> Result<Vec<u8>> {
        let s = self.bytes(n)?;
        if s.last() != Some(&0) || s[0] == 0 {
            return Err(Errno::EINVAL);
        }
        Ok(until_nul(&s).to_vec())
    }

    fn context(&mut self) -> Result<Text> {
        let id = self.u32()? as usize;
        let context = id.checked_sub(1).and_then(|n| self.contexts.get(n));
        context.copied().ok_or(Errno::EINVAL)
    }

    fn kind(&mut self) -> Result<Kind> {
        let [kind] = self.number()?;
        Kind::ALL
            .get(usize::from(kind))
            .copied()
            .ok_or(Errno::EINVAL)
    }
}

impl FileContexts {
    fn empty() -> Self {
        Self {
            text: Vec::new(),
            nodes: vec![Node::new(Text { start: 0, len: 0 }, None)],
            dist_subs: Vec::new(),
            subs: Vec::new(),
        }
    }

    /// Those of the policy in this directory, for example `/etc/selinux/targeted`.
    pub fn open(policy_root: &str) -> Result<Self> {
        let path = format!("{policy_root}/contexts/files/file_contexts");
        let mut db = Self::empty();
        db.dist_subs = read_substitutions(&format!("{path}.subs_dist"))?;
        db.subs = read_substitutions(&format!("{path}.subs"))?;
        db.add(&path, 0)?;
        for (n, suffix) in ["homedirs", "local"].into_iter().enumerate() {
            match db.add(&format!("{path}.{suffix}"), n as u8 + 1) {
                Ok(()) | Err(Errno::ENOENT) => {}
                Err(e) => return Err(e),
            }
        }
        for node in &mut db.nodes {
            let path = |l: &Literal| &db.text[l.path.start as usize..][..l.path.len as usize];
            node.literals
                .sort_by(|a, b| path(a).cmp(path(b)).then(b.input.cmp(&a.input)));
        }
        Ok(db)
    }

    /// `process_file()`: the newer one of the file and what was compiled from it, the other one if there is something wrong with that.
    fn add(&mut self, path: &str, input: u8) -> Result {
        let compiled = format!("{path}.bin");
        let time = |path: &str| stat(path).map(|st| st.st_mtime);
        let (first, second) = match (time(path), time(&compiled)) {
            (Ok(t), Ok(c)) if c >= t => (compiled.as_str(), path),
            (Ok(_), Ok(_)) => (path, compiled.as_str()),
            (Ok(_), Err(_)) => (path, path),
            (Err(_), Ok(_)) => (compiled.as_str(), compiled.as_str()),
            (Err(_), Err(_)) => return Err(Errno::ENOENT),
        };
        let file = io(File::open(first))?;
        self.add_file(&file, input).or_else(|_e| {
            let file = io(File::open(second))?;
            self.add_file(&file, input)
        })
    }

    fn add_file(&mut self, mut file: &File, input: u8) -> Result {
        let mut magic = [0; 4];
        let n = io(file.read(&mut magic))?;
        io(file.rewind())?;
        if n == magic.len() {
            if u32::from_be_bytes(magic) == MAGIC_COMPILED_FCONTEXT {
                return self.add_compiled(file, input);
            }
            // An older version of it
            if u32::from_le_bytes(magic) == MAGIC_COMPILED_FCONTEXT {
                return Err(Errno::EINVAL);
            }
        }
        let mut text = Vec::new();
        io(file.take(u32::MAX.into()).read_to_end(&mut text))?;
        self.add_text(&text, input)
    }

    fn add_text(&mut self, text: &[u8], input: u8) -> Result {
        for (n, line) in text.split_inclusive(|c| *c == b'\n').enumerate() {
            let line_no = u32::try_from(n + 1).map_err(|_e| Errno::EFBIG)?;
            let (fields, n) = fields(line)?;
            let (regex, kind, context) = match fields[..n] {
                [] => continue,
                [_] => return Err(Errno::EINVAL),
                [regex, context] => (regex, Kind::All, context),
                [regex, kind, context, ..] => {
                    let kind = Kind::from_text(kind).ok_or(Errno::EINVAL)?;
                    (regex, kind, context)
                }
            };
            let context = self.store(context)?;
            self.insert(regex, kind, context, input, line_no)?;
        }
        Ok(())
    }

    fn store(&mut self, s: &[u8]) -> Result<Text> {
        let start = u32::try_from(self.text.len()).map_err(|_e| Errno::EFBIG)?;
        let len = u32::try_from(s.len()).map_err(|_e| Errno::EFBIG)?;
        self.text.extend_from_slice(s);
        Ok(Text { start, len })
    }

    fn get(&self, t: Text) -> &[u8] {
        &self.text[t.start as usize..][..t.len as usize]
    }

    /// Where the child with this stem is, or belongs.
    fn find_child(&self, node: usize, stem: &[u8]) -> std::result::Result<usize, usize> {
        let children = &self.nodes[node].children;
        children
            .binary_search_by(|c| self.get(self.nodes[*c].stem).cmp(stem))
            .map(|n| children[n])
    }

    fn child(&mut self, node: usize, stem: &[u8]) -> Result<usize> {
        match self.find_child(node, stem) {
            Ok(child) => Ok(child),
            Err(at) => {
                let stem = self.store(stem)?;
                let child = self.nodes.len();
                self.nodes.push(Node::new(stem, Some(node)));
                self.nodes[node].children.insert(at, child);
                Ok(child)
            }
        }
    }

    /// `insert_spec()`
    fn insert(&mut self, regex: &[u8], kind: Kind, context: Text, input: u8, line: u32) -> Result {
        let (prefix, n) = literal_prefix(regex);
        let literal = n == regex.len();
        let path = if literal { &prefix[..] } else { regex };

        let mut node = 0;
        let mut at = 0;
        let mut depth = 0;
        while depth < NODE_MAX_DEPTH && !(literal && path.get(at) != Some(&b'/')) {
            let rest = path.get(at + 1..).unwrap_or_default();
            let Some(len) = rest.iter().position(|c| *c == b'/') else {
                break;
            };
            at += len + 1;
            if len == 0 {
                continue;
            }
            let stem = if literal {
                Cow::Borrowed(&rest[..len])
            } else if let Some(stem) = simplify(&rest[..len]) {
                stem
            } else {
                break;
            };
            node = self.child(node, &stem)?;
            depth += 1;
        }

        if literal {
            let path = self.store(&prefix)?;
            self.nodes[node].literals.push(Literal {
                path,
                context,
                kind,
                input,
            });
            return Ok(());
        }
        let regex = self.new_regex(regex, kind, context, input, line)?;
        self.nodes[node].regexes.push(regex);
        Ok(())
    }

    fn new_regex(
        &mut self,
        regex: &[u8],
        kind: Kind,
        context: Text,
        input: u8,
        line: u32,
    ) -> Result<Regex> {
        let prefix = if starts_with_its_prefix(regex) {
            let (prefix, n) = literal_prefix(regex);
            // The last one may be optional.
            if matches!(regex.get(n), Some(b'?' | b'*' | b'+' | b'{')) {
                self.store(&prefix[..prefix.len().saturating_sub(1)])?
            } else {
                self.store(&prefix)?
            }
        } else {
            self.store(b"")?
        };
        Ok(Regex {
            pattern: self.store(regex)?,
            prefix,
            context,
            line,
            kind,
            input,
            compiled: OnceLock::new(),
        })
    }

    /// `load_mmap()`: all of it or nothing. The patterns in there are of no use to us: they are what PCRE2 has compiled.
    fn add_compiled(&mut self, file: &File, input: u8) -> Result {
        let left = u64::try_from(fstat(file)?.st_size).map_err(|_e| Errno::EINVAL)?;
        let mut c = Compiled {
            file: BufReader::with_capacity(64 * 1024, file),
            left,
            contexts: Vec::new(),
            input,
        };
        c.u32()?;
        if c.u32()? != COMPILED_FCONTEXT_TREE_LAYOUT {
            return Err(Errno::EINVAL);
        }
        // The version of PCRE2, and the size of its numbers
        for _ in 0..2 {
            let len = c.u32()?;
            c.skip(len)?;
        }
        let _n_specs: [u8; 8] = c.number()?;

        let mut part = Self::empty();
        for _ in 0..c.count(3)? {
            let len = c.u16()?;
            if matches!(len, 0 | u16::MAX) {
                return Err(Errno::EINVAL);
            }
            let context = c.bytes(len)?;
            let context = part.store(until_nul(&context))?;
            c.contexts.push(context);
        }
        if c.u16()? != 1 {
            return Err(Errno::EINVAL);
        }
        c.skip(1)?;
        part.add_compiled_node(&mut c, 0, 0)?;
        self.merge(part)
    }

    /// Everything of a node but its stem
    fn add_compiled_node(&mut self, c: &mut Compiled<'_>, node: usize, depth: usize) -> Result {
        if depth >= COMPILED_MAX_DEPTH {
            return Err(Errno::EINVAL);
        }
        let n_literals = c.count(16)?;
        for _ in 0..n_literals {
            let context = c.context()?;
            let len = c.u16()?;
            let regex = c.string(len)?;
            let len = c.u16()?;
            let path = c.string(len)?;
            if usize::from(len) - 1 > regex.len() {
                return Err(Errno::EINVAL);
            }
            let path = self.store(&path)?;
            let kind = c.kind()?;
            let input = c.input;
            self.nodes[node].literals.push(Literal {
                path,
                context,
                kind,
                input,
            });
        }
        let n_regexes = c.count(14)?;
        for _ in 0..n_regexes {
            let context = c.context()?;
            let line = c.u32()?;
            if matches!(line, 0 | u32::MAX) {
                return Err(Errno::EINVAL);
            }
            let len = c.u16()?;
            let regex = c.string(len)?;
            if usize::from(c.u16()?) > regex.len() {
                return Err(Errno::EINVAL);
            }
            let kind = c.kind()?;
            let len = c.u32()?;
            c.skip(len)?;
            let regex = self.new_regex(&regex, kind, context, c.input, line)?;
            self.nodes[node].regexes.push(regex);
        }
        let n_children = c.count(14)?;
        for _ in 0..n_children {
            let len = c.u16()?;
            let stem = c.string(len)?;
            // They have to be sorted.
            if self.nodes[node]
                .children
                .last()
                .is_some_and(|last| self.get(self.nodes[*last].stem) >= &stem[..])
            {
                return Err(Errno::EINVAL);
            }
            let child = self.child(node, &stem)?;
            self.add_compiled_node(c, child, depth + 1)?;
        }
        if depth > 0 && n_literals == 0 && n_regexes == 0 && n_children == 0 {
            return Err(Errno::EINVAL);
        }
        Ok(())
    }

    fn merge(&mut self, part: Self) -> Result {
        if self.text.len() + part.text.len() > u32::MAX as usize {
            return Err(Errno::EFBIG);
        }
        let mut places = Vec::with_capacity(part.nodes.len());
        for node in &part.nodes {
            // A parent comes before its children.
            places.push(match node.parent {
                None => 0,
                Some(parent) => self.child(places[parent], part.get(node.stem))?,
            });
        }
        let offset = u32::try_from(self.text.len()).map_err(|_e| Errno::EFBIG)?;
        self.text.extend_from_slice(&part.text);
        let moved = |t: &mut Text| t.start += offset;
        for (node, place) in part.nodes.into_iter().zip(places) {
            self.nodes[place]
                .literals
                .extend(node.literals.into_iter().map(|mut l| {
                    moved(&mut l.path);
                    moved(&mut l.context);
                    l
                }));
            self.nodes[place]
                .regexes
                .extend(node.regexes.into_iter().map(|mut r| {
                    moved(&mut r.pattern);
                    moved(&mut r.prefix);
                    moved(&mut r.context);
                    r
                }));
        }
        Ok(())
    }

    /// The node of the last directory that has one
    fn deepest_node(&self, path: &[u8]) -> usize {
        let mut node = 0;
        let mut rest = path;
        while let Some(r) = rest.strip_prefix(b"/") {
            let Some(len) = r.iter().position(|c| *c == b'/') else {
                break;
            };
            if len > 0 {
                match self.find_child(node, &r[..len]) {
                    Ok(child) => node = child,
                    Err(_) => break,
                }
            }
            rest = &r[len..];
        }
        node
    }

    fn matches(&self, regex: &Regex, path: &[u8]) -> Result<bool> {
        if !path.starts_with(self.get(regex.prefix)) {
            return Ok(false);
        }
        let compiled = regex.compiled.get_or_init(|| {
            let regex = self.get(regex.pattern);
            if regex.len() >= REGEX_MAX {
                return None;
            }
            let anchored = [b"(?s)^", regex, b"$"].concat();
            Pattern::new(&anchored, false).map(Box::new).ok()
        });
        let pattern = compiled.as_ref().ok_or(Errno::EINVAL)?;
        pattern
            .find(path)
            .map(|m| m.is_some())
            .map_err(|_e| Errno::ENOENT)
    }

    /// `ENOENT` if the policy has no label for it, or says that it is to have none.
    pub fn lookup(&self, path: &str, mode: libc::mode_t) -> Result<String> {
        let mut path = path.as_bytes().to_vec();
        path.dedup_by(|a, b| *a == b'/' && *b == b'/');
        if path.is_empty() {
            return Err(Errno::EINVAL);
        }
        if path.len() > 1 && path.last() == Some(&b'/') {
            path.pop();
        }
        let path = match substitute(&self.subs, &path) {
            Some(p) => substitute(&self.dist_subs, &p).unwrap_or(p),
            None => substitute(&self.dist_subs, &path).unwrap_or(path),
        };

        let context = self.find(&path, Kind::from_mode(mode))?;
        let context = self.get(context);
        if context == NO_LABEL {
            return Err(Errno::ENOENT);
        }
        Ok(String::from_utf8_lossy(context).into_owned())
    }

    /// `lookup_check_node()`
    fn find(&self, path: &[u8], kind: Kind) -> Result<Text> {
        let mut node = self.deepest_node(path);
        let literals = &self.nodes[node].literals;
        let first = literals.partition_point(|l| self.get(l.path) < path);
        if let Some(l) = literals[first..]
            .iter()
            .take_while(|l| self.get(l.path) == path)
            .find(|l| l.kind.matches(kind))
        {
            return Ok(l.context);
        }

        let mut found: Option<&Regex> = None;
        loop {
            for regex in self.nodes[node].regexes.iter().rev() {
                if found.is_some_and(|f| (regex.input, regex.line) < (f.input, f.line)) {
                    break;
                }
                if !regex.kind.matches(kind) || !self.matches(regex, path)? {
                    continue;
                }
                if self.get(regex.context) == NO_LABEL {
                    return Err(Errno::ENOENT);
                }
                found = Some(regex);
                break;
            }
            match self.nodes[node].parent {
                Some(parent) => node = parent,
                None => return found.map(|f| f.context).ok_or(Errno::ENOENT),
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/selinux_file_contexts.rs"]
mod tests;
