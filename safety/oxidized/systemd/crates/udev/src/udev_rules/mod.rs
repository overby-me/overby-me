//! `src/udev/udev-rules.c`: reading rules, and applying them to events.

mod apply;
mod check;
mod parse;
#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;

use bitflags::bitflags;
use sd_basic::conf_files::{ConfFilesFlags, conf_files_list_strv_full};
use sd_basic::conf_parser::{StatsByPath, config_get_stats_by_path, stats_by_path_equal};
use sd_basic::constants::conf_paths;
use sd_basic::log::{Cause, LOG_ERR, LOG_WARNING};
use sd_basic::{Result, log_debug, log_debug_errno, log_warning_errno};
use sd_device::log_device_internal;
use sd_varlink::json::FormatFlags;

use crate::udev_def::{ResolveNameTiming, UdevBuiltinCommand};

pub use apply::{udev_rules_apply_static_dev_perms, udev_rules_apply_to_event};
pub use parse::{udev_rule_parse_value, udev_rules_parse_file};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operator {
    Match,
    NoMatch,
    Add,
    Remove,
    Assign,
    AssignFinal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatchKind {
    Empty,
    /// No special characters.
    Plain,
    /// With an empty alternative, e.g. `|foo`.
    PlainWithEmpty,
    Glob,
    GlobWithEmpty,
    /// `subsystem`, `bus` or `class`, which all mean the same.
    Subsystem,
}

/// How to compare. Assignments have no kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MatchType {
    kind: Option<MatchKind>,
    remove_trailing_whitespace: bool,
    case_insensitive: bool,
}

impl MatchType {
    /// Whether it is of this kind and nothing special.
    fn is_just(self, kind: MatchKind) -> bool {
        self == Self {
            kind: Some(kind),
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubstituteType {
    Plain,
    /// With % or $.
    Format,
    /// `[SUBSYSTEM/KERNEL]ATTRIBUTE`
    Subsys,
}

/// The tokens of a line are processed in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum TokenType {
    MatchAction,
    MatchDevpath,
    MatchKernel,
    MatchDevlink,
    MatchName,
    MatchEnv,
    MatchConst,
    MatchTag,
    MatchSubsystem,
    MatchDriver,
    MatchAttr,
    MatchSysctl,

    // About the device or one of its parents, the same for all of them.
    MatchParentsKernel,
    MatchParentsSubsystem,
    MatchParentsDriver,
    MatchParentsAttr,
    MatchParentsTag,

    MatchTest,
    MatchProgram,
    ImportFile,
    ImportProgram,
    ImportBuiltin,
    ImportDb,
    ImportCmdline,
    ImportParent,
    /// Of `MatchProgram`.
    MatchResult,

    // Everything from here on is an assignment.
    OptionsDump,
    OptionsStringEscapeNone,
    OptionsStringEscapeReplace,
    OptionsDbPersist,
    OptionsInotifyWatch,
    OptionsDevlinkPriority,
    OptionsLogLevel,
    AssignOwner,
    AssignGroup,
    AssignMode,
    AssignOwnerId,
    AssignGroupId,
    AssignModeId,
    AssignTag,
    OptionsStaticNode,
    AssignSeclabel,
    AssignEnv,
    AssignName,
    AssignDevlink,
    AssignAttr,
    AssignSysctl,
    RunBuiltin,
    RunProgram,
}

impl TokenType {
    fn is_match(self) -> bool {
        self <= Self::MatchResult
    }

    fn is_for_parents(self) -> bool {
        (Self::MatchParentsKernel..=Self::MatchParentsTag).contains(&self)
    }

    /// Whether the value is a list of alternatives.
    fn has_alternatives(self) -> bool {
        self < Self::MatchTest || self == Self::MatchResult
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct LineType: u32 {
        const HAS_NAME = 1 << 0;
        /// Also OWNER=, GROUP= or MODE=.
        const HAS_DEVLINK = 1 << 1;
        const HAS_STATIC_NODE = 1 << 2;
        const HAS_GOTO = 1 << 3;
        const HAS_LABEL = 1 << 4;
        const UPDATE_SOMETHING = 1 << 5;
        /// By a GOTO.
        const IS_REFERENCED = 1 << 6;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TokenData {
    None,
    /// What is in braces after the key.
    Attribute(String),
    /// For `TEST`, if one was given.
    TestMode(Option<libc::mode_t>),
    /// The UID, GID or mode to assign.
    Id(u32),
    Bool(bool),
    Int(i32),
    Builtin(UdevBuiltinCommand),
    Format(FormatFlags),
}

#[derive(Debug)]
struct UdevRuleToken {
    r#type: TokenType,
    op: Operator,
    match_type: MatchType,
    attr_subst_type: Option<SubstituteType>,
    value: String,
    /// `value` split up, if the type says so.
    alternatives: Vec<String>,
    data: TokenData,
    /// As it was written, for messages.
    token_str: String,
}

impl UdevRuleToken {
    fn attribute(&self) -> &str {
        match &self.data {
            TokenData::Attribute(a) => a,
            _ => "",
        }
    }
}

#[derive(Debug)]
struct UdevRuleLine {
    line_number: u32,
    r#type: LineType,
    label: Option<String>,
    goto_label: Option<String>,
    /// The index of a line of the same file.
    goto_line: Option<usize>,
    tokens: Vec<UdevRuleToken>,
}

#[derive(Debug)]
pub struct UdevRuleFile {
    filename: String,
    /// For "udevadm verify": a bit for each log level.
    issues: Cell<u32>,
    lines: Vec<UdevRuleLine>,
}

impl UdevRuleFile {
    /// A message about a line while reading the file.
    fn log(&self, line_nr: u32, level: i32, error: impl Into<Cause>, message: fmt::Arguments<'_>) {
        self.issues.set(self.issues.get() | 1 << level);
        log_device_internal(
            None,
            level,
            error,
            (file!(), line!(), module_path!()),
            format_args!("{}:{line_nr} {message}", self.filename),
        );
    }
}

pub struct UdevRules {
    resolve_name_timing: ResolveNameTiming,
    known_users: HashMap<String, libc::uid_t>,
    known_groups: HashMap<String, libc::gid_t>,
    stats_by_path: StatsByPath,
    files: Vec<UdevRuleFile>,
}

/// Refers to a file of the [`UdevRules`] it was read into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UdevRuleFileId(usize);

pub fn udev_rules_new(resolve_name_timing: ResolveNameTiming) -> UdevRules {
    UdevRules {
        resolve_name_timing,
        known_users: HashMap::new(),
        known_groups: HashMap::new(),
        stats_by_path: StatsByPath::new(),
        files: Vec::new(),
    }
}

/// A bit for each log level that messages about the file had.
pub fn udev_rule_file_get_issues(rules: &UdevRules, file: UdevRuleFileId) -> u32 {
    rules.files[file.0].issues.get()
}

/// Reads the files in the directories `extra` and in those of the system.
pub fn udev_rules_load(
    resolve_name_timing: ResolveNameTiming,
    extra: &[String],
) -> Result<UdevRules> {
    let mut rules = udev_rules_new(resolve_name_timing);
    let directories: Vec<String> = extra
        .iter()
        .cloned()
        .chain(conf_paths("udev/rules.d"))
        .collect();
    let flags = ConfFilesFlags::REGULAR | ConfFilesFlags::FILTER_MASKED;
    let files = conf_files_list_strv_full(Some(".rules"), None, flags, &directories)
        .map_err(|e| log_debug_errno!(e, "Failed to enumerate rules files"))?;
    for c in &files {
        if let Err(e) = udev_rules_parse_file(&mut rules, c, false) {
            log_debug_errno!(
                e,
                "Failed to read rules file '{}', ignoring",
                c.original_path
            );
        }
    }
    Ok(rules)
}

pub fn udev_rules_should_reload(rules: Option<&UdevRules>) -> bool {
    let Some(rules) = rules else { return true };
    let dirs = conf_paths("udev/rules.d");
    let dirs: Vec<&str> = dirs.iter().map(String::as_str).collect();
    match config_get_stats_by_path(".rules", None, ConfFilesFlags::empty(), &dirs, false) {
        Err(e) => {
            log_warning_errno!(e, "Failed to get stats of udev rules, ignoring");
            true
        }
        Ok(stats) if !stats_by_path_equal(&rules.stats_by_path, &stats) => {
            log_debug!("Udev rules need reloading");
            true
        }
        Ok(_) => false,
    }
}

/// What the C macros of these names log.
const ERROR: i32 = LOG_ERR;
const WARNING: i32 = LOG_WARNING;
