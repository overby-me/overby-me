//! `src/shared/module-util.c`: loading kernel modules.
//!
//! Upstream uses libkmod for that. Here is as much of it as `kmod_module_probe_insert_module()`
//! needs, with the same configuration files, indexes and order of loading.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{CString, c_void};
use std::fs::File;
use std::ops::Deref;
use std::os::fd::AsRawFd;
use std::process::Command;
use std::ptr::{NonNull, null_mut};

use crate::conf_files::{ConfFilesFlags, conf_files_list_strv};
use crate::config::MODULES_DIRS;
use crate::errno::{Errno, Result, errno_of};
use crate::fileio::{read_full_file, read_one_line_file};
use crate::glob_util::fnmatch;
use crate::log::{LOG_DEBUG, LOG_ERR, LOG_INFO, LOG_NOTICE, LOG_WARNING};
use crate::proc_cmdline::{ProcCmdlineFlags, proc_cmdline_key_streq, proc_cmdline_parse};

const CONFIG_DIRS: [&str; 5] = [
    "/etc/modprobe.d",
    "/run/modprobe.d",
    "/usr/local/lib/modprobe.d",
    "/usr/lib/modprobe.d",
    "/lib/modprobe.d",
];

const MODULE_INIT_COMPRESSED_FILE: u32 = 4;

/// A file whose pages all processes share, which matters for the many workers of udev.
struct Mapping {
    address: NonNull<c_void>,
    size: usize,
}

impl Mapping {
    fn open(path: &str) -> Result<Self> {
        let f = File::open(path).map_err(|e| errno_of(&e))?;
        let size = f.metadata().map_err(|e| errno_of(&e))?.len() as usize;
        // SAFETY: a new mapping, at an address that the kernel chooses. It keeps the file open.
        let p = unsafe {
            libc::mmap(
                null_mut(),
                size,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                f.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(Errno::last());
        }
        let address = NonNull::new(p).ok_or(Errno::ENOMEM)?;
        Ok(Self { address, size })
    }
}

impl Deref for Mapping {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: mapped until drop() with this size. depmod does not change its files, but replaces them.
        unsafe { std::slice::from_raw_parts(self.address.as_ptr().cast(), self.size) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: from mmap(), and nobody can have a reference to it any more.
        unsafe { libc::munmap(self.address.as_ptr(), self.size) };
    }
}

/// What depmod writes: a trie of keys that can be patterns, all numbers in big endian.
struct Index(Box<dyn Deref<Target = [u8]>>);

const INDEX_MAGIC: u32 = 0xb007_f457;
const INDEX_VERSION_MAJOR: u32 = 2;
const INDEX_NODE_PREFIX: u32 = 0x8000_0000;
const INDEX_NODE_VALUES: u32 = 0x4000_0000;
const INDEX_NODE_CHILDS: u32 = 0x2000_0000;
const INDEX_NODE_MASK: u32 = 0x0fff_ffff;

#[derive(Default)]
struct IndexNode<'a> {
    prefix: &'a [u8],
    /// The first character, and an offset for it and each following one.
    children: (u8, &'a [u8]),
    /// With their priorities.
    values: Vec<(u32, &'a str)>,
}

impl Index {
    fn open(path: &str) -> Result<Self> {
        let index = Self(Box::new(Mapping::open(path)?));
        if index.u32_at(0) != Some(INDEX_MAGIC)
            || index.u32_at(4).map(|v| v >> 16) != Some(INDEX_VERSION_MAJOR)
        {
            return Err(Errno::EINVAL);
        }
        Ok(index)
    }

    fn u32_at(&self, offset: usize) -> Option<u32> {
        Some(u32::from_be_bytes(
            self.0.get(offset..offset + 4)?.try_into().ok()?,
        ))
    }

    fn str_at(&self, offset: usize) -> Option<&[u8]> {
        let rest = self.0.get(offset..)?;
        Some(&rest[..rest.iter().position(|b| *b == 0)?])
    }

    /// `None` if there is none, or the file is broken.
    fn node(&self, offset: u32) -> Option<IndexNode<'_>> {
        let mut p = (offset & INDEX_NODE_MASK) as usize;
        if p == 0 {
            return None;
        }
        let mut node = IndexNode::default();
        if offset & INDEX_NODE_PREFIX != 0 {
            node.prefix = self.str_at(p)?;
            p += node.prefix.len() + 1;
        }
        if offset & INDEX_NODE_CHILDS != 0 {
            let (first, last) = (*self.0.get(p)?, *self.0.get(p + 1)?);
            let len = 4 * (usize::from(last.checked_sub(first)?) + 1);
            node.children = (first, self.0.get(p + 2..p + 2 + len)?);
            p += 2 + len;
        }
        if offset & INDEX_NODE_VALUES != 0 {
            let n = self.u32_at(p)?;
            p += 4;
            for _ in 0..n {
                let value = self.str_at(p + 4)?;
                node.values
                    .push((self.u32_at(p)?, std::str::from_utf8(value).ok()?));
                p += 4 + value.len() + 1;
            }
        }
        Some(node)
    }

    fn root(&self) -> Option<IndexNode<'_>> {
        self.node(self.u32_at(8)?)
    }

    fn child(&self, node: &IndexNode<'_>, c: u8) -> Option<IndexNode<'_>> {
        let i = usize::from(c.checked_sub(node.children.0)?) * 4;
        let offset = node.children.1.get(i..i + 4)?;
        self.node(u32::from_be_bytes(offset.try_into().ok()?))
    }

    fn search(&self, key: &str) -> Option<&str> {
        let mut key = key.as_bytes();
        let mut node = self.root()?;
        loop {
            key = key.strip_prefix(node.prefix)?;
            match key.split_first() {
                None => return node.values.first().map(|(_, v)| *v),
                Some((c, rest)) => (node, key) = (self.child(&node, *c)?, rest),
            }
        }
    }

    /// The values of all patterns that `key` matches, by priority.
    fn searchwild(&self, key: &str) -> Vec<&str> {
        let mut found = Vec::new();
        self.searchwild_below(self.root(), key, &mut found);
        found.sort_by_key(|(priority, _)| *priority);
        found.into_iter().map(|(_, v)| v).collect()
    }

    fn searchwild_below<'a>(
        &'a self,
        node: Option<IndexNode<'a>>,
        mut key: &str,
        found: &mut Vec<(u32, &'a str)>,
    ) {
        let Some(mut node) = node else { return };
        loop {
            if let Some(special) = node.prefix.iter().position(|b| b"*?[".contains(b)) {
                if key.as_bytes().starts_with(&node.prefix[..special])
                    && let Some(key) = key.get(special..)
                {
                    let mut pattern = node.prefix[special..].to_vec();
                    self.match_all_below(&node, &mut pattern, key, found);
                }
                return;
            }
            let Some(rest) = key.as_bytes().strip_prefix(node.prefix) else {
                return;
            };
            key = &key[key.len() - rest.len()..];

            for c in *b"*?[" {
                if let Some(child) = self.child(&node, c) {
                    let mut pattern = vec![c];
                    pattern.extend_from_slice(child.prefix);
                    self.match_all_below(&child, &mut pattern, key, found);
                }
            }
            let Some(c) = key.as_bytes().first() else {
                found.append(&mut node.values);
                return;
            };
            match (self.child(&node, *c), key.get(1..)) {
                (Some(child), Some(rest)) => (node, key) = (child, rest),
                _ => return,
            }
        }
    }

    /// `pattern` is the part from the first wildcard up to and including `node`.
    fn match_all_below<'a>(
        &'a self,
        node: &IndexNode<'a>,
        pattern: &mut Vec<u8>,
        key: &str,
        found: &mut Vec<(u32, &'a str)>,
    ) {
        for i in 0..node.children.1.len() / 4 {
            let c = node.children.0 + i as u8;
            if let Some(child) = self.child(node, c) {
                let len = pattern.len();
                pattern.push(c);
                pattern.extend_from_slice(child.prefix);
                self.match_all_below(&child, pattern, key, found);
                pattern.truncate(len);
            }
        }
        if !node.values.is_empty() && std::str::from_utf8(pattern).is_ok_and(|p| fnmatch(p, key, 0))
        {
            found.extend_from_slice(&node.values);
        }
    }
}

/// modprobe.d and the kernel command line. Everything is in the order of the files.
#[derive(Default)]
struct Config {
    /// Pattern and module.
    aliases: Vec<(String, String)>,
    blacklist: HashSet<String>,
    options: Vec<(String, String)>,
    install: Vec<(String, String)>,
    remove: Vec<String>,
    /// Pattern of modules, and what to load before and after them.
    softdeps: Vec<(String, Vec<String>, Vec<String>)>,
}

/// Dashes are the same as underscores, except in a character class. `None` if there is a bracket without the other one.
fn alias_normalize(alias: &str) -> Option<String> {
    let mut in_class = false;
    let normalized = alias.chars().map(|c| {
        match c {
            '[' => in_class = true,
            ']' if !in_class => return None,
            ']' => in_class = false,
            '-' if !in_class => return Some('_'),
            _ => {}
        }
        Some(c)
    });
    let normalized = normalized.collect::<Option<String>>()?;
    (!in_class).then_some(normalized)
}

/// The name of a module, or of a file with one.
fn modname_normalize(name: &str) -> String {
    let name = name.split('.').next().unwrap_or_default();
    name.replace('-', "_")
}

/// The lines of a file, where one that ends with a backslash goes on in the next. Another character after a backslash is itself.
fn wrapped_lines(contents: &str) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut chars = contents.chars();
    while let Some(c) = chars.next() {
        let c = match c {
            '\n' => {
                lines.push(String::new());
                continue;
            }
            '\\' => match chars.next() {
                Some('\n') | None => continue,
                Some(c) => c,
            },
            c => c,
        };
        if let Some(line) = lines.last_mut() {
            line.push(c);
        }
    }
    lines.pop_if(|l| l.is_empty());
    lines
}

impl Config {
    fn parse_file(&mut self, contents: &str) {
        for line in wrapped_lines(contents) {
            let blank = |c| matches!(c, ' ' | '\t');
            let line = line.trim_start_matches(blank);
            let (command, line) = line.split_once(blank).unwrap_or((line, ""));
            let line = line.trim_start_matches(blank);
            let (name, rest) = line.split_once(blank).unwrap_or((line, ""));
            if command.starts_with('#') || name.is_empty() {
                continue;
            }
            let Some(name) = alias_normalize(name) else {
                continue;
            };
            let mut words = rest.split_ascii_whitespace();
            match command {
                "alias" => {
                    if let Some(module) = words.next().and_then(alias_normalize) {
                        self.aliases.push((name, module));
                    }
                }
                "blacklist" => {
                    self.blacklist.insert(name);
                }
                // The others are nothing without something behind the name.
                _ if rest.is_empty() => {}
                "options" => self.options.push((name, rest.trim_ascii().to_owned())),
                "install" => self.install.push((name, rest.trim_ascii().to_owned())),
                "remove" => self.remove.push(name),
                "softdep" => {
                    let (mut lists, mut current) = ([Vec::new(), Vec::new()], None);
                    for word in words {
                        match (word, current) {
                            ("pre:", _) => current = Some(0),
                            ("post:", _) => current = Some(1),
                            (_, Some(i)) => lists[i].push(word.to_owned()),
                            _ => {}
                        }
                    }
                    let [pre, post] = lists;
                    self.softdeps.push((name, pre, post));
                }
                _ => {}
            }
        }
    }

    /// `module.option=value` and `modprobe.blacklist=module,...`. Spaces are only allowed in a value between quotes, which stay: the kernel
    /// wants them.
    fn parse_kcmdline(&mut self, line: &str) {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum State {
            Ignore,
            Module,
            Param,
            Value,
        }
        let (mut state, mut quoted) = (State::Module, false);
        // Where the word begins, whether it had a quote there, and where its parts begin.
        let (mut start, mut whole_quoted, mut param, mut value) = (0, false, 0, 0);
        for (i, c) in line.bytes().chain(*b" ").enumerate() {
            match c {
                b'"' => {
                    quoted = !quoted;
                    if quoted && state == State::Module && i == start {
                        whole_quoted = true;
                        start = i + 1;
                    } else if state != State::Value {
                        state = State::Ignore;
                    }
                }
                b' ' | b'\n' | b'\t' | 0x0b | 0x0c | b'\r' => {
                    let end = i == line.len();
                    if quoted && !end {
                        if state != State::Value {
                            state = State::Ignore;
                        }
                        continue;
                    }
                    if !quoted && matches!(state, State::Param | State::Value) {
                        let module = &line[start..param - 1];
                        // Boot loaders move the quote to the front.
                        let param = if whole_quoted && state == State::Value {
                            format!("{}\"{}", &line[param..value], &line[value..i])
                        } else {
                            line[param..i].to_owned()
                        };
                        self.add_from_kcmdline(module, param);
                    }
                    (state, start, whole_quoted) = (State::Module, i + 1, false);
                }
                b'.' if state == State::Module => (state, param) = (State::Param, i + 1),
                b'.' if state == State::Param => state = State::Ignore,
                b'=' if state == State::Param => (state, value) = (State::Value, i + 1),
                b'=' if state == State::Module => state = State::Ignore,
                _ => {}
            }
        }
    }

    fn add_from_kcmdline(&mut self, module: &str, param: String) {
        if module == "modprobe"
            && let Some(modules) = param.strip_prefix("blacklist=")
        {
            // As they are: with dashes they are nobody's name.
            self.blacklist.extend(modules.split(',').map(str::to_owned));
        } else if let Some(module) = alias_normalize(module) {
            self.options.push((module, param));
        }
    }

    /// modprobe.d, what depmod wrote about soft dependencies, and the kernel command line. Everything is below `root`.
    fn read(root: &str, dirname: &str) -> Result<Self> {
        let mut config = Self::default();
        let dirs = CONFIG_DIRS.map(|d| format!("{root}{d}"));
        let mut files = conf_files_list_strv(Some(".conf"), None, ConfFilesFlags::empty(), &dirs)?;
        files.push(format!("{dirname}/modules.softdep"));
        for path in files {
            match read_full_file(&path) {
                Ok(contents) => config.parse_file(&String::from_utf8_lossy(&contents)),
                Err(e) => {
                    crate::log_debug_errno!(e, "Failed to read {path}, ignoring");
                }
            }
        }
        match read_full_file(&format!("{root}/proc/cmdline")) {
            Ok(line) => config.parse_kcmdline(&String::from_utf8_lossy(&line)),
            Err(e) => {
                crate::log_debug_errno!(e, "Failed to read kernel command line, ignoring");
            }
        }
        Ok(config)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InitState {
    Builtin,
    Live,
    Coming,
    Going,
}

struct Probe {
    name: String,
    /// Not just wanted by a softdep.
    required: bool,
    ignorecmd: bool,
}

/// `struct kmod_ctx`
pub struct KmodCtx {
    dirname: String,
    config: Config,
    indexes: HashMap<&'static str, OnceCell<Option<Index>>>,
}

const MODULES_DEP: &str = "modules.dep.bin";
const MODULES_ALIAS: &str = "modules.alias.bin";
const MODULES_SYMBOLS: &str = "modules.symbols.bin";
const MODULES_BUILTIN_ALIAS: &str = "modules.builtin.alias.bin";
const MODULES_BUILTIN: &str = "modules.builtin.bin";
const INDEXES: [&str; 5] = [
    MODULES_DEP,
    MODULES_ALIAS,
    MODULES_SYMBOLS,
    MODULES_BUILTIN_ALIAS,
    MODULES_BUILTIN,
];

impl KmodCtx {
    fn new(dirname: String, config: Config) -> Self {
        Self {
            dirname,
            config,
            indexes: INDEXES.map(|name| (name, OnceCell::new())).into(),
        }
    }

    /// `kmod_load_resources()`: once and early, instead of by each child process for itself. What is not there is looked for again when
    /// it is needed.
    fn load_resources(&self) {
        for name in INDEXES {
            if let Ok(index) = Index::open(&format!("{}/{name}", self.dirname)) {
                let _ = self.indexes[name].set(Some(index));
            }
        }
    }

    fn index(&self, name: &str) -> Option<&Index> {
        self.indexes[name]
            .get_or_init(|| {
                let path = format!("{}/{name}", self.dirname);
                Index::open(&path)
                    .map_err(|e| crate::log_debug_errno!(e, "Failed to open module index {path}"))
                    .ok()
            })
            .as_ref()
    }

    /// Path, and what has to be loaded before, in this order.
    fn dep(&self, name: &str) -> Option<(String, Vec<String>)> {
        let (path, deps) = self.index(MODULES_DEP)?.search(name)?.split_once(':')?;
        let path = if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("{}/{path}", self.dirname)
        };
        let name = |path: &str| modname_normalize(path.rsplit('/').next().unwrap_or(path));
        Some((
            path,
            deps.split_ascii_whitespace().rev().map(name).collect(),
        ))
    }

    fn is_builtin(&self, name: &str) -> bool {
        self.index(MODULES_BUILTIN)
            .is_some_and(|index| index.search(name).is_some())
    }

    /// Everything a name or modalias stands for, from the first source that knows it. `EINVAL` if nothing can have such a name.
    fn lookup(&self, alias: &str) -> Result<Vec<String>> {
        let alias = alias_normalize(alias).ok_or(Errno::EINVAL)?;
        let known = |known: bool| {
            if known {
                vec![alias.clone()]
            } else {
                Vec::new()
            }
        };
        let owned = |values: Vec<&str>| {
            values
                .into_iter()
                .map(modname_normalize)
                .collect::<Vec<_>>()
        };
        let index = |name| self.index(name);

        let from_config = || {
            let matching = self
                .config
                .aliases
                .iter()
                .filter(|(pattern, _)| fnmatch(pattern, &alias, 0));
            matching.map(|(_, module)| module.clone()).collect()
        };
        let from_dep = || known(index(MODULES_DEP).is_some_and(|i| i.search(&alias).is_some()));
        let from_symbols = || match index(MODULES_SYMBOLS) {
            Some(i) if alias.starts_with("symbol:") => owned(i.searchwild(&alias)),
            _ => Vec::new(),
        };
        let from_commands = || {
            let c = &self.config;
            known(c.install.iter().any(|(m, _)| *m == alias) || c.remove.contains(&alias))
        };
        let from_aliases = |name| {
            index(name)
                .map(|i| owned(i.searchwild(&alias)))
                .unwrap_or_default()
        };
        let from_builtin = || known(self.is_builtin(&alias));

        let sources: [&dyn Fn() -> Vec<String>; 7] = [
            &from_config,
            &from_dep,
            &from_symbols,
            &from_commands,
            &|| from_aliases(MODULES_ALIAS),
            &|| from_aliases(MODULES_BUILTIN_ALIAS),
            &from_builtin,
        ];
        let mut modules = sources
            .iter()
            .map(|source| source())
            .find(|l| !l.is_empty())
            .unwrap_or_default();
        let mut seen = HashSet::new();
        modules.retain(|m| seen.insert(m.clone()));
        Ok(modules)
    }

    fn get_initstate(&self, name: &str) -> Result<InitState> {
        if self.is_builtin(name) {
            return Ok(InitState::Builtin);
        }
        let path = format!("/sys/module/{name}");
        match read_one_line_file(&format!("{path}/initstate")).as_deref() {
            Ok("live") => Ok(InitState::Live),
            Ok("coming") => Ok(InitState::Coming),
            Ok("going") => Ok(InitState::Going),
            Ok(_) => Err(Errno::EINVAL),
            Err(_) if std::path::Path::new(&path).is_dir() => Ok(InitState::Coming),
            Err(e) => Err(*e),
        }
    }

    fn fill_softdep(
        &self,
        name: &str,
        required: bool,
        visited: &mut HashSet<String>,
        list: &mut Vec<Probe>,
    ) {
        let softdep = self
            .config
            .softdeps
            .iter()
            .find(|(pattern, _, _)| fnmatch(pattern, name, 0));
        let (pre, post) =
            softdep.map_or((&[][..], &[][..]), |(_, pre, post)| (&pre[..], &post[..]));
        let lookup = |names: &[String]| {
            names
                .iter()
                .flat_map(|n| self.lookup(n).unwrap_or_default())
                .collect::<Vec<_>>()
        };
        let (pre, post) = (lookup(pre), lookup(post));

        for name in &pre {
            self.get_probe_list(name, false, visited, list);
        }
        let ignorecmd = !pre.is_empty() || !post.is_empty();
        list.push(Probe {
            name: name.to_owned(),
            required,
            ignorecmd,
        });
        for name in &post {
            self.get_probe_list(name, false, visited, list);
        }
    }

    fn get_probe_list(
        &self,
        name: &str,
        required: bool,
        visited: &mut HashSet<String>,
        list: &mut Vec<Probe>,
    ) {
        if !visited.insert(name.to_owned()) {
            return;
        }
        for dep in self.dep(name).map(|(_, deps)| deps).unwrap_or_default() {
            self.fill_softdep(&dep, required, visited, list);
        }
        self.fill_softdep(name, required, visited, list);
    }

    fn get_options(&self, name: &str) -> String {
        let options = self
            .config
            .options
            .iter()
            .filter(|(module, _)| module == name);
        options
            .map(|(_, options)| options.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn insert_module(&self, name: &str, options: &str) -> Result {
        let (path, _) = self.dep(name).ok_or(Errno::ENOENT)?;
        let f = File::open(&path).map_err(|e| errno_of(&e))?;
        // The kernel decompresses the format it was built with.
        let compressed = [".ko.xz", ".ko.gz", ".ko.zst"]
            .iter()
            .any(|suffix| path.ends_with(suffix));
        let flags = if compressed {
            MODULE_INIT_COMPRESSED_FILE
        } else {
            0
        };
        let options = CString::new(options).map_err(|_e| Errno::EINVAL)?;
        // SAFETY: the options end with NUL.
        let r = unsafe {
            libc::syscall(
                libc::SYS_finit_module,
                f.as_raw_fd(),
                options.as_ptr(),
                flags,
            )
        };
        Errno::result(r).map(drop)
    }

    fn do_install_commands(&self, name: &str, command: &str, options: &str) -> Result {
        let command = command.replace("$CMDLINE_OPTS", options);
        crate::log_debug!("Running install command '{command}' for module {name}");
        match Command::new("/bin/sh")
            .args(["-c", &command])
            .env("MODPROBE_MODULE", name)
            .status()
        {
            Ok(status) if status.success() => Ok(()),
            _ => Err(Errno::EINVAL),
        }
    }

    /// Returns false if the module is on the deny list.
    fn probe_insert_module(&self, name: &str) -> Result<bool> {
        if self.config.blacklist.contains(name) {
            return Ok(false);
        }

        let mut list = Vec::new();
        self.get_probe_list(name, true, &mut HashSet::new(), &mut list);
        // A softdep may have come first, but a dependency is required nevertheless.
        let mut required: HashSet<String> = list
            .iter()
            .filter(|m| m.required)
            .map(|m| m.name.clone())
            .collect();
        required.extend(self.dep(name).map(|(_, deps)| deps).unwrap_or_default());

        for m in &list {
            if matches!(
                self.get_initstate(&m.name),
                Ok(InitState::Live | InitState::Builtin)
            ) {
                continue;
            }
            let options = self.get_options(&m.name);
            let install = self
                .config
                .install
                .iter()
                .find(|(module, _)| fnmatch(module, &m.name, 0));
            let r = match install {
                Some((_, command)) if !m.ignorecmd => {
                    self.do_install_commands(&m.name, command, &options)
                }
                _ => self.insert_module(&m.name, &options),
            };
            match r {
                Err(e) if e != Errno::EEXIST && required.contains(&m.name) => return Err(e),
                _ => {}
            }
        }
        Ok(true)
    }
}

fn denylist_of_the_kernel() -> Result<Vec<String>> {
    let mut denylist = Vec::new();
    proc_cmdline_parse(
        |key, value| {
            if proc_cmdline_key_streq(key, "module_blacklist")
                && !crate::proc_cmdline::proc_cmdline_value_missing(key, value)
            {
                denylist.extend(value.unwrap_or_default().split(',').map(str::to_owned));
            }
            Ok(())
        },
        ProcCmdlineFlags::empty(),
    )?;
    Ok(denylist)
}

/// `verbose` is about everything that is not a debug message.
pub fn module_load_and_warn(ctx: &KmodCtx, module: &str, verbose: bool) -> Result {
    let level = |level| if verbose { level } else { LOG_DEBUG };
    crate::log_debug!("Loading module: {module}");

    let modlist = ctx.lookup(module).map_err(|e| {
        crate::log_full_errno!(
            level(LOG_ERR),
            e,
            "Failed to look up module alias '{module}'"
        )
    })?;
    if modlist.is_empty() {
        crate::log_full!(level(LOG_ERR), "Failed to find module '{module}'");
        return Err(Errno::ENOENT);
    }

    let mut ret = Ok(());
    let mut denylist: Option<Vec<String>> = None;
    for name in modlist {
        match ctx.get_initstate(&name) {
            Ok(InitState::Builtin) => {
                crate::log_full!(level(LOG_INFO), "Module '{name}' is built in")
            }
            Ok(InitState::Live) => crate::log_debug!("Module '{name}' is already loaded"),
            _ => match ctx.probe_insert_module(&name) {
                Ok(true) => crate::log_full!(level(LOG_INFO), "Inserted module '{name}'"),
                Ok(false) => {
                    crate::log_full!(level(LOG_INFO), "Module '{name}' is deny-listed (by kmod)")
                }
                Err(e) => {
                    if e == Errno::EPERM {
                        let denylist = denylist.get_or_insert_with(|| {
                            denylist_of_the_kernel().unwrap_or_else(|e| {
                                crate::log_full_errno!(
                                    level(LOG_WARNING),
                                    e,
                                    "Failed to parse kernel command line, ignoring"
                                );
                                Vec::new()
                            })
                        });
                        if denylist.contains(&name) {
                            crate::log_full!(
                                level(LOG_INFO),
                                "Module '{name}' is deny-listed (by kernel)"
                            );
                            continue;
                        }
                    }
                    let severity = match e {
                        Errno::ENODEV => LOG_NOTICE,
                        Errno::ENOENT => LOG_WARNING,
                        _ => LOG_ERR,
                    };
                    crate::log_full_errno!(level(severity), e, "Failed to insert module '{name}'");
                    if !matches!(e, Errno::ENODEV | Errno::ENOENT) {
                        ret = Err(e);
                    }
                }
            },
        }
    }
    ret
}

/// Where the modules of a kernel are.
pub fn modules_dirname(release: &str) -> String {
    let mut dirs = MODULES_DIRS.split(':').map(|d| format!("{d}/{release}"));
    let last = dirs.next_back().unwrap_or_default();
    dirs.find(|d| std::path::Path::new(d).is_dir())
        .unwrap_or(last)
}

/// Reads the configuration, for modules of the running kernel.
pub fn module_setup_context() -> Result<KmodCtx> {
    let uts = nix::sys::utsname::uname()?;
    let dirname = modules_dirname(uts.release().to_str().ok_or(Errno::EINVAL)?);

    let config = Config::read("", &dirname)?;
    let ctx = KmodCtx::new(dirname, config);
    ctx.load_resources();
    Ok(ctx)
}

#[cfg(test)]
#[path = "tests/module_util.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/kmod_testsuite.rs"]
mod kmod_testsuite;
