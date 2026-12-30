//! `src/context.c` and `src/xkbcomp/include.c` of libxkbcommon: where the files are, and what becomes of messages.

use std::cell::OnceCell;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::os::unix::ffi::{OsStrExt, OsStringExt};

use nix::unistd::{AccessFlags, eaccess};
use sd_basic::env_util::secure_getenv;

/// The numbers of messages that have one.
pub mod id {
    pub const INVALID_PATH: u16 = 161;
    pub const INSUFFICIENT_BUFFER_SIZE: u16 = 134;
    pub const INVALID_INCLUDE_STATEMENT: u16 = 203;
    pub const UNSUPPORTED_GROUP_INDEX: u16 = 237;
    pub const INCLUDED_FILE_NOT_FOUND: u16 = 338;
    pub const RECURSIVE_INCLUDE: u16 = 386;
    pub const INVALID_FILE_ENCODING: u16 = 542;
    pub const CANNOT_RESOLVE_RMLVO: u16 = 595;
    pub const NO_VALID_DEFAULT_INCLUDE_PATH: u16 = 632;
    pub const INVALID_INCLUDED_FILE: u16 = 661;
    pub const RULES_INVALID_LAYOUT_INDEX_PERCENT_EXPANSION: u16 = 762;
    pub const INVALID_XKB_SYNTAX: u16 = 769;
    pub const KEYMAP_COMPILATION_FAILED: u16 = 822;
    pub const INVALID_RULES_SYNTAX: u16 = 967;
    pub const INVALID_IDENTIFIER: u16 = 949;
    pub const INTEGER_OVERFLOW: u16 = 52;
    pub const UNSUPPORTED_MODIFIER_MASK: u16 = 60;
    pub const EXPECTED_ARRAY_ENTRY: u16 = 77;
    pub const UNDECLARED_VIRTUAL_MODIFIER: u16 = 123;
    pub const WRONG_STATEMENT_TYPE: u16 = 150;
    pub const INVALID_SET_DEFAULT_STATEMENT: u16 = 254;
    pub const UNSUPPORTED_SHIFT_LEVEL: u16 = 312;
    pub const UNKNOWN_OPERATOR: u16 = 345;
    pub const GLOBAL_DEFAULTS_WRONG_SCOPE: u16 = 428;
    pub const INVALID_OPERATION: u16 = 478;
    pub const INVALID_ACTION_FIELD: u16 = 563;
    pub const WRONG_FIELD_TYPE: u16 = 578;
    pub const INVALID_REAL_MODIFIER: u16 = 623;
    pub const UNKNOWN_DEFAULT_FIELD: u16 = 639;
    pub const UNSUPPORTED_SYMBOLS_FIELD: u16 = 711;
    pub const INVALID_EXPRESSION_TYPE: u16 = 784;
    pub const INVALID_VALUE: u16 = 796;
    pub const UNKNOWN_FIELD: u16 = 812;
    pub const UNKNOWN_ACTION_TYPE: u16 = 844;
    pub const CONFLICTING_KEY_ACTION: u16 = 883;
    pub const CONFLICTING_KEY_SYMBOLS_ENTRY: u16 = 901;
}

/// `PATH_MAX`, with the NUL at the end.
const MAX_PATH: usize = 4096;

/// Where xkeyboard-config was up to version 2.44, and has a link still.
const OLD_ROOT: &str = "/usr/share/X11/xkb";

/// The directories of xkeyboard-config: the one for all, the one of the administrator, and those where other packages
/// have directories of their own.
#[derive(Clone, Debug)]
pub struct Paths {
    pub root: OsString,
    pub extra: OsString,
    pub versioned_extensions: OsString,
    pub unversioned_extensions: OsString,
}

impl Default for Paths {
    fn default() -> Self {
        let path = |variable: &str, default: &str| {
            secure_getenv(variable).map_or_else(|| OsString::from(default), OsString::from)
        };
        Self {
            root: path("XKB_CONFIG_ROOT", "/usr/share/xkeyboard-config-2"),
            extra: path("XKB_CONFIG_EXTRA_PATH", "/etc/xkb"),
            versioned_extensions: path(
                "XKB_CONFIG_VERSIONED_EXTENSIONS_PATH",
                "/usr/share/xkeyboard-config-2.d",
            ),
            unversioned_extensions: path(
                "XKB_CONFIG_UNVERSIONED_EXTENSIONS_PATH",
                "/usr/share/xkeyboard-config.d",
            ),
        }
    }
}

/// What a file is for, which names its directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileType {
    Keycodes,
    Types,
    Compat,
    Symbols,
    Geometry,
    Keymap,
    Rules,
}

impl FileType {
    pub fn directory(self) -> &'static str {
        match self {
            Self::Keycodes => "keycodes",
            Self::Types => "types",
            Self::Compat => "compat",
            Self::Symbols => "symbols",
            Self::Geometry => "geometry",
            Self::Keymap => "keymap",
            Self::Rules => "rules",
        }
    }
}

impl fmt::Display for FileType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Keycodes => "xkb_keycodes",
            Self::Types => "xkb_types",
            Self::Compat => "xkb_compatibility",
            Self::Symbols => "xkb_symbols",
            Self::Geometry => "xkb_geometry",
            Self::Keymap => "xkb_keymap",
            Self::Rules => "rules",
        })
    }
}

/// Text that may be anything.
pub fn lossy(text: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(text)
}

pub struct Context<'a> {
    pub paths: Paths,
    /// Those that are there, and the others.
    includes: OnceCell<(Vec<OsString>, Vec<OsString>)>,
    log: &'a dyn Fn(String),
}

impl<'a> Context<'a> {
    /// Gives `log` every message about an error. There are none for warnings.
    pub fn new(paths: Paths, log: &'a dyn Fn(String)) -> Self {
        Self {
            paths,
            includes: OnceCell::new(),
            log,
        }
    }

    /// Only looks into these directories.
    pub fn with_includes(includes: Vec<OsString>, log: &'a dyn Fn(String)) -> Self {
        let context = Self::new(Paths::default(), log);
        context.includes.get_or_init(|| (includes, Vec::new()));
        context
    }

    /// A message with one of the numbers of [`id`].
    pub fn error(&self, id: u16, text: impl fmt::Display) {
        (self.log)(format!("[XKB-{id:03}] {text}"));
    }

    pub fn plain_error(&self, text: impl fmt::Display) {
        (self.log)(text.to_string());
    }

    /// `xkb_context_include_path_append_default()`
    fn find_includes(&self) -> (Vec<OsString>, Vec<OsString>) {
        let is_usable = |path: &OsStr| {
            std::fs::metadata(path).is_ok_and(|m| m.is_dir())
                && eaccess(path, AccessFlags::R_OK | AccessFlags::X_OK).is_ok()
        };
        let mut paths = Vec::new();
        let home = secure_getenv("HOME");
        if let Some(config) = secure_getenv("XDG_CONFIG_HOME") {
            paths.push(format!("{config}/xkb").into());
        } else if let Some(home) = &home {
            paths.push(format!("{home}/.config/xkb").into());
        }
        if let Some(home) = &home {
            paths.push(format!("{home}/.xkb").into());
        }
        paths.push(self.paths.extra.clone());

        let mut seen = Vec::new();
        for directory in [
            &self.paths.versioned_extensions,
            &self.paths.unversioned_extensions,
        ] {
            let mut names: Vec<_> = std::fs::read_dir(directory)
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.file_name())
                .filter(|name| !seen.contains(name))
                .map(|name| (std::path::Path::new(directory).join(&name), name))
                .filter(|(path, _)| path.is_dir())
                .collect();
            names.sort();
            for (path, name) in names {
                paths.push(path.into());
                seen.push(name);
            }
        }

        let root = &self.paths.root;
        paths.push(root.clone());
        if !is_usable(root) && !root.is_empty() {
            paths.push(OLD_ROOT.into());
        }
        paths.into_iter().partition(|path| is_usable(path))
    }

    pub fn includes(&self) -> &(Vec<OsString>, Vec<OsString>) {
        self.includes.get_or_init(|| {
            let includes = self.find_includes();
            if includes.0.is_empty() {
                self.error(
                    id::NO_VALID_DEFAULT_INCLUDE_PATH,
                    format_args!(
                        "Failed to add any default include path (system path: {})",
                        self.paths.root.display()
                    ),
                );
            }
            includes
        })
    }

    /// Whether there is anything to compile a keymap from.
    pub fn has_includes(&self) -> bool {
        !self.includes().0.is_empty()
    }

    fn log_includes(&self) {
        let (paths, failed) = self.includes();
        let error = |text: fmt::Arguments<'_>| self.error(id::INCLUDED_FILE_NOT_FOUND, text);
        if paths.is_empty() {
            error(format_args!("There are no include paths to search"));
        } else {
            error(format_args!("{} include paths searched:", paths.len()));
        }
        for path in paths {
            error(format_args!("\t{}", path.display()));
        }
        if !failed.is_empty() {
            error(format_args!(
                "{} include paths could not be added:",
                failed.len()
            ));
        }
        for path in failed {
            error(format_args!("\t{}", path.display()));
        }
    }

    /// `FindFileInXkbPath()`: the files with this name in all directories from the one with this number on. If it is
    /// `required`, a message says that there is none.
    pub fn find_files(
        &self,
        name: &[u8],
        kind: FileType,
        required: bool,
    ) -> impl Iterator<Item = OsString> {
        let (mut number, mut is_known) = (0, false);
        std::iter::from_fn(move || {
            while let Some(directory) = self.includes().0.get(number) {
                number += 1;
                let directory = directory.as_bytes();
                let path = [directory, b"/", kind.directory().as_bytes(), b"/", name].concat();
                if path.len() >= MAX_PATH {
                    self.error(
                        id::INVALID_PATH,
                        format_args!(
                            "Path is too long: expected max length of {MAX_PATH}, got: {}",
                            lossy(&path)
                        ),
                    );
                    continue;
                }
                let path = OsString::from_vec(path);
                if crate::open_file(&path).is_ok() {
                    is_known = true;
                    return Some(path);
                }
            }
            if required && !is_known {
                is_known = true;
                self.log_missing(name, kind);
            }
            None
        })
    }

    fn log_missing(&self, name: &[u8], kind: FileType) {
        self.error(
            id::INCLUDED_FILE_NOT_FOUND,
            format_args!(
                "Couldn't find file \"{}/{}\" in include paths",
                kind.directory(),
                lossy(name)
            ),
        );
        self.log_includes();
    }
}
