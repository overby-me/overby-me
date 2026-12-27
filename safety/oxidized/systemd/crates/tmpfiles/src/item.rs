//! A line of the configuration, and what its type means.

use std::cell::Cell;

use sd_basic::acl_util::ParsedAcl;
use sd_basic::time::Usec;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct OperationMask: u32 {
        const CREATE = 1 << 0;
        const REMOVE = 1 << 1;
        const CLEAN = 1 << 2;
        const PURGE = 1 << 3;
    }

    /// Which timestamps have to be old for something to be cleaned up.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct AgeBy: u32 {
        const ATIME = 1 << 0;
        const BTIME = 1 << 1;
        const CTIME = 1 << 2;
        const MTIME = 1 << 3;

        const DEFAULT_FILE = Self::ATIME.bits() | Self::BTIME.bits() | Self::CTIME.bits() | Self::MTIME.bits();
        /// Not the change time, since that is changed by deleting something in the directory.
        const DEFAULT_DIR = Self::ATIME.bits() | Self::BTIME.bits() | Self::MTIME.bits();
    }
}

macro_rules! item_types {
    ($($(#[$meta:meta])* $name:ident = $c:literal,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        #[repr(u8)]
        pub enum ItemType { $($(#[$meta])* $name = $c),* }

        impl ItemType {
            pub fn new(c: u8) -> Option<Self> {
                match c {
                    $($c => Some(Self::$name),)*
                    _ => None,
                }
            }
        }
    };
}

item_types! {
    // These take file names
    CreateFile = b'f',
    TruncateFile = b'F',
    CreateDirectory = b'd',
    TruncateDirectory = b'D',
    CreateSubvolume = b'v',
    CreateSubvolumeInheritQuota = b'q',
    CreateSubvolumeNewQuota = b'Q',
    CreateFifo = b'p',
    CreateSymlink = b'L',
    CreateCharDevice = b'c',
    CreateBlockDevice = b'b',
    CopyFiles = b'C',

    // These take globs
    WriteFile = b'w',
    EmptyDirectory = b'e',
    SetXattr = b't',
    RecursiveSetXattr = b'T',
    SetAcl = b'a',
    RecursiveSetAcl = b'A',
    SetFcaps = b'k',
    RecursiveSetFcaps = b'K',
    SetAttribute = b'h',
    RecursiveSetAttribute = b'H',
    IgnorePath = b'x',
    IgnoreDirectoryPath = b'X',
    RemovePath = b'r',
    RecursiveRemovePath = b'R',
    RelabelPath = b'z',
    RecursiveRelabelPath = b'Z',
    AdjustMode = b'm',
}

use ItemType::*;

impl ItemType {
    pub fn as_char(self) -> char {
        self as u8 as char
    }

    fn creates(self) -> bool {
        matches!(
            self,
            CreateFile
                | TruncateFile
                | CreateDirectory
                | TruncateDirectory
                | CreateSubvolume
                | CreateSubvolumeInheritQuota
                | CreateSubvolumeNewQuota
                | CreateFifo
                | CreateSymlink
                | CreateCharDevice
                | CreateBlockDevice
                | CopyFiles
        )
    }

    pub fn needs_purge(self) -> bool {
        self.creates() || matches!(self, WriteFile | EmptyDirectory)
    }

    pub fn needs_glob(self) -> bool {
        !self.creates()
    }

    pub fn takes_ownership(self) -> bool {
        self.needs_purge()
            || matches!(
                self,
                IgnorePath | IgnoreDirectoryPath | RemovePath | RecursiveRemovePath
            )
    }

    pub fn supports_ignore_if_target_missing(self) -> bool {
        self == CreateSymlink
    }
}

/// What to clear and then to set in a set of capabilities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FCapsPatch {
    pub mask: u64,
    pub set: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FCapsUpdate {
    pub rootuid: Option<libc::uid_t>,
    pub inheritable: FCapsPatch,
    pub permitted: FCapsPatch,
    pub effective: FCapsPatch,
}

/// An owner or a mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setting<T> {
    pub value: T,
    /// Leave existing files alone.
    pub only_create: bool,
}

/// The arguments of ioctl_iflags(2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attributes {
    pub value: u32,
    pub mask: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub type_: ItemType,
    pub path: String,
    pub argument: Option<String>,
    /// Takes precedence over `argument`.
    pub binary_argument: Option<Vec<u8>>,
    pub xattrs: Vec<(String, String)>,
    pub acl: ParsedAcl,
    pub fcaps: Option<FCapsUpdate>,
    pub uid: Option<Setting<libc::uid_t>>,
    pub gid: Option<Setting<libc::gid_t>>,
    /// For the types that need a mode even if none was specified. Only applied to existing files if
    /// `mode_set`.
    pub mode: libc::mode_t,
    pub mode_set: bool,
    pub mode_only_create: bool,
    /// Leave out bits that nobody has at present.
    pub mask_perms: bool,
    pub age: Option<Usec>,
    pub age_by_file: AgeBy,
    pub age_by_dir: AgeBy,
    pub major_minor: libc::dev_t,
    pub attributes: Option<Attributes>,

    pub keep_first_level: bool,
    pub append_or_force: bool,
    pub allow_failure: bool,
    pub try_replace: bool,
    pub purge: bool,
    pub ignore_if_target_missing: bool,

    pub done: Cell<OperationMask>,
}

impl Item {
    /// Everything apart from the type and the path is unset.
    pub fn new(type_: ItemType, path: String) -> Self {
        Self {
            type_,
            path,
            argument: None,
            binary_argument: None,
            xattrs: Vec::new(),
            acl: ParsedAcl::default(),
            fcaps: None,
            uid: None,
            gid: None,
            mode: 0,
            mode_set: false,
            mode_only_create: false,
            mask_perms: false,
            age: None,
            age_by_file: AgeBy::DEFAULT_FILE,
            age_by_dir: AgeBy::DEFAULT_DIR,
            major_minor: 0,
            attributes: None,
            keep_first_level: false,
            append_or_force: false,
            allow_failure: false,
            try_replace: false,
            purge: false,
            ignore_if_target_missing: false,
            done: Cell::default(),
        }
    }

    pub fn data(&self) -> &[u8] {
        self.binary_argument
            .as_deref()
            .or(self.argument.as_deref().map(str::as_bytes))
            .unwrap_or(&[])
    }

    pub fn has_argument(&self) -> bool {
        self.binary_argument.is_some() || self.argument.is_some()
    }

    /// The argument of a type that always has one.
    pub fn arg(&self) -> &str {
        self.argument.as_deref().unwrap_or("")
    }
}
