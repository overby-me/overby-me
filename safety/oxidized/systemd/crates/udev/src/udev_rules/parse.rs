//! From text to [`UdevRules`].

use std::fmt;
use std::fs::File;
use std::io::BufReader;
use std::os::fd::AsFd;

use nix::fcntl::OFlag;
use sd_basic::conf_files::ConfFile;
use sd_basic::escape::{UnescapeFlags, cunescape};
use sd_basic::fd_util::fd_reopen;
use sd_basic::fileio::read_line;
use sd_basic::fs_util::stat_warn_permissions;
use sd_basic::glob_util::string_is_glob;
use sd_basic::log::{Cause, LOG_DEBUG, LOG_NOTICE, log_level_from_string};
use sd_basic::parse_util::{parse_mode, safe_atoi};
use sd_basic::sd_messages::SD_MESSAGE_SYSTEM_ACCOUNT_REQUIRED;
use sd_basic::string_util::{DIGITS, WHITESPACE, in_charset};
use sd_basic::uid_classification::{gid_is_system, uid_is_system};
use sd_basic::user_util::{strerror_group, strerror_user};
use sd_basic::{Errno, Result, log_debug, log_struct, log_warning_errno};
use sd_device::device_property_can_set;
use sd_userdb::userdb::{UserDBFlags, groupdb_by_name, userdb_by_name};
use sd_varlink::json::FormatFlags;

use super::check::{check_token_delimiters, check_tokens_order, udev_check_rule_line};
use super::{
    ERROR, LineType, MatchKind, MatchType, Operator, SubstituteType, TokenData, TokenType,
    UdevRuleFile, UdevRuleFileId, UdevRuleLine, UdevRuleToken, UdevRules, WARNING,
};
use crate::udev_builtin::udev_builtin_lookup;
use crate::udev_def::{ResolveNameTiming, UDEV_LINE_SIZE};
use crate::udev_format::udev_check_format;

const USERDB_FLAGS: UserDBFlags = UserDBFlags::SUPPRESS_SHADOW
    .union(UserDBFlags::PARSE_NUMERIC)
    .union(UserDBFlags::SYNTHESIZE_NUMERIC);

fn is_space(c: char) -> bool {
    WHITESPACE.contains(c)
}

fn skip_leading_whitespace(s: &str) -> &str {
    s.trim_start_matches(is_space)
}

/// The UID of a name or number in a rule. A number need not have a record if it is one for the system.
pub(super) fn resolve_user(name: &str) -> Result<libc::uid_t> {
    Ok(userdb_by_name(name, None, USERDB_FLAGS)?.uid)
}

pub(super) fn resolve_group(name: &str) -> Result<libc::gid_t> {
    Ok(groupdb_by_name(name, None, USERDB_FLAGS)?.gid)
}

/// One line while it is parsed.
struct Parser<'a> {
    rules: &'a mut UdevRules,
    file: &'a UdevRuleFile,
    line: UdevRuleLine,
}

/// `KEY{attr}op"value"`
struct RawToken<'a> {
    key: &'a str,
    attr: Option<&'a str>,
    op: Operator,
    value: String,
    is_case_insensitive: bool,
    token_str: &'a str,
}

impl Parser<'_> {
    fn log(&self, level: i32, error: impl Into<Cause>, message: fmt::Arguments<'_>) {
        self.file.log(self.line.line_number, level, error, message);
    }

    fn warn(&self, message: fmt::Arguments<'_>) {
        self.log(WARNING, None, message);
    }

    /// Logs an error that makes the line invalid.
    fn invalid(&self, message: fmt::Arguments<'_>) -> Errno {
        self.log(ERROR, None, message);
        Errno::EINVAL
    }

    fn invalid_op(&self, key: &str) -> Errno {
        self.invalid(format_args!("Invalid operator for {key}."))
    }

    fn invalid_attr(&self, key: &str) -> Errno {
        self.invalid(format_args!("Invalid attribute for {key}."))
    }

    fn check_value_format_and_warn(&self, key: &str, value: &str, nonempty: bool) {
        let (offset, hint) = match udev_check_format(value) {
            _ if nonempty && value.is_empty() => (0, "empty value"),
            Err((offset, hint)) => (offset + 1, hint),
            Ok(()) => return,
        };
        self.invalid(format_args!(
            "Invalid value \"{value}\" for {key} (char {offset}: {hint}), ignoring."
        ));
    }

    fn check_attr_format_and_warn(&self, key: &str, attr: Option<&str>) -> Result {
        let attr = attr
            .filter(|a| !a.is_empty())
            .ok_or_else(|| self.invalid_attr(key))?;
        if let Err((offset, hint)) = udev_check_format(attr) {
            self.invalid(format_args!(
                "Invalid attribute \"{attr}\" for {key} (char {}: {hint}), ignoring.",
                offset + 1
            ));
        }
        Ok(())
    }

    fn warn_not_system(&self, kind: &str, name: &str) {
        log_struct!(
            WARNING,
            ["MESSAGE_ID" => SD_MESSAGE_SYSTEM_ACCOUNT_REQUIRED],
            "{}:{} {} {name} configured to own a device node is not a system {}. \
             Support for device node ownership by non-system accounts is deprecated and will be removed in the future.",
            self.file.filename,
            self.line.line_number,
            if kind == "user" { "User" } else { "Group" },
            kind
        );
    }

    fn rule_resolve_user(&mut self, name: &str) -> Result<libc::uid_t> {
        if let Some(uid) = self.rules.known_users.get(name) {
            return Ok(*uid);
        }
        let uid = resolve_user(name).inspect_err(|e| {
            self.log(
                ERROR,
                Cause::Field(*e),
                format_args!(
                    "Failed to resolve user '{name}', ignoring: {}",
                    strerror_user(*e)
                ),
            );
        })?;
        if !uid_is_system(uid) {
            self.warn_not_system("user", name);
        }
        self.rules.known_users.insert(name.to_owned(), uid);
        Ok(uid)
    }

    fn rule_resolve_group(&mut self, name: &str) -> Result<libc::gid_t> {
        if let Some(gid) = self.rules.known_groups.get(name) {
            return Ok(*gid);
        }
        let gid = resolve_group(name).inspect_err(|e| {
            self.log(
                ERROR,
                Cause::Field(*e),
                format_args!(
                    "Failed to resolve group '{name}', ignoring: {}",
                    strerror_group(*e)
                ),
            );
        })?;
        if !gid_is_system(gid) {
            self.warn_not_system("group", name);
        }
        self.rules.known_groups.insert(name.to_owned(), gid);
        Ok(gid)
    }

    fn rule_line_add_token(
        &mut self,
        t: TokenType,
        token: &RawToken,
        value: &str,
        data: TokenData,
    ) {
        let mut op = token.op;
        let mut match_type = MatchType {
            case_insensitive: token.is_case_insensitive,
            ..MatchType::default()
        };
        let mut alternatives = Vec::new();

        if t.is_match() {
            let mut kind = match value {
                "subsystem" | "bus" | "class" if t == TokenType::MatchSubsystem => {
                    MatchKind::Subsystem
                }
                "" => MatchKind::Empty,
                "?*" => {
                    op = if op == Operator::Match {
                        Operator::NoMatch
                    } else {
                        Operator::Match
                    };
                    MatchKind::Empty
                }
                v if string_is_glob(v) => MatchKind::Glob,
                _ => MatchKind::Plain,
            };
            if t.has_alternatives() {
                alternatives = value
                    .split('|')
                    .filter(|a| !a.is_empty())
                    .map(str::to_owned)
                    .collect();
                if value.split('|').any(str::is_empty) {
                    kind = match kind {
                        MatchKind::Glob => MatchKind::GlobWithEmpty,
                        MatchKind::Plain => MatchKind::PlainWithEmpty,
                        kind => kind,
                    };
                }
            }
            match_type.kind = Some(kind);
        }

        let mut attr_subst_type = None;
        if matches!(t, TokenType::MatchAttr | TokenType::MatchParentsAttr)
            && let TokenData::Attribute(attr) = &data
        {
            // Without whitespace at the end the value cannot be meant to match some.
            match_type.remove_trailing_whitespace = value
                .as_bytes()
                .last()
                .is_some_and(|b| !matches!(b, b' ' | b'\t'..=b'\r'));
            attr_subst_type = Some(rule_get_substitution_type(attr));
        }

        self.line.r#type |= match t {
            TokenType::AssignName => LineType::HAS_NAME,
            TokenType::AssignDevlink
            | TokenType::AssignOwner
            | TokenType::AssignGroup
            | TokenType::AssignMode
            | TokenType::AssignOwnerId
            | TokenType::AssignGroupId
            | TokenType::AssignModeId => LineType::HAS_DEVLINK,
            TokenType::OptionsStaticNode => LineType::HAS_STATIC_NODE,
            TokenType::MatchProgram
            | TokenType::ImportFile
            | TokenType::ImportProgram
            | TokenType::ImportBuiltin
            | TokenType::ImportDb
            | TokenType::ImportCmdline
            | TokenType::ImportParent => LineType::UPDATE_SOMETHING,
            t if !t.is_match() => LineType::UPDATE_SOMETHING,
            _ => LineType::empty(),
        };
        self.line.tokens.push(UdevRuleToken {
            r#type: t,
            op,
            match_type,
            attr_subst_type,
            value: value.to_owned(),
            alternatives,
            data,
            token_str: token.token_str.to_owned(),
        });
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one function in C, an arm for each key"
    )]
    fn parse_token(&mut self, token: &mut RawToken) -> Result {
        use TokenType as T;
        let (key, attr) = (token.key, token.attr);
        let is_match = matches!(token.op, Operator::Match | Operator::NoMatch);
        let value = token.value.clone();
        let data = TokenData::Attribute(attr.unwrap_or_default().to_owned());

        if !is_match && token.is_case_insensitive {
            return Err(self.invalid(format_args!(
                "Invalid prefix 'i' for '{key}'. The 'i' prefix can be specified only for '==' or '!=' operator."
            )));
        }

        let only_match = match key {
            "ACTION" => Some(T::MatchAction),
            "DEVPATH" => Some(T::MatchDevpath),
            "KERNEL" => Some(T::MatchKernel),
            "SUBSYSTEM" => Some(T::MatchSubsystem),
            "DRIVER" => Some(T::MatchDriver),
            "KERNELS" => Some(T::MatchParentsKernel),
            "SUBSYSTEMS" => Some(T::MatchParentsSubsystem),
            "DRIVERS" => Some(T::MatchParentsDriver),
            "TAGS" => Some(T::MatchParentsTag),
            "RESULT" => Some(T::MatchResult),
            _ => None,
        };
        if let Some(t) = only_match {
            if attr.is_some() {
                return Err(self.invalid_attr(key));
            }
            if !is_match {
                return Err(self.invalid_op(key));
            }
            if t == T::MatchSubsystem && matches!(value.as_str(), "bus" | "class") {
                self.warn(format_args!(
                    "\"{value}\" must be specified as \"subsystem\"."
                ));
            }
            self.rule_line_add_token(t, token, &value, TokenData::None);
            return Ok(());
        }

        const KEYS_WITHOUT_ATTR: [&str; 10] = [
            "SYMLINK", "NAME", "TAG", "PROGRAM", "OPTIONS", "OWNER", "GROUP", "MODE", "GOTO",
            "LABEL",
        ];
        if attr.is_some() && KEYS_WITHOUT_ATTR.contains(&key) {
            return Err(self.invalid_attr(key));
        }
        // An operator that makes no sense for the key, but whose meaning is clear.
        let assume_assign =
            |p: &Self, token: &mut RawToken, unusual: &[Operator], operators: &str| {
                if unusual.contains(&token.op) {
                    p.warn(format_args!(
                        "{key} key takes {operators} operator, assuming '='."
                    ));
                    token.op = Operator::Assign;
                }
            };

        match key {
            "SYMLINK" => {
                if !is_match {
                    self.check_value_format_and_warn(key, &value, false);
                }
                let t = if is_match {
                    T::MatchDevlink
                } else {
                    T::AssignDevlink
                };
                self.rule_line_add_token(t, token, &value, TokenData::None);
            }
            "NAME" => {
                if token.op == Operator::Remove {
                    return Err(self.invalid_op(key));
                }
                assume_assign(self, token, &[Operator::Add], "'==', '!=', '=', or ':='");
                if !is_match {
                    if value == "%k" {
                        return Err(self.invalid(format_args!(
                            "Ignoring NAME=\"%k\", as it will take no effect."
                        )));
                    }
                    if value.is_empty() {
                        return Err(self.invalid(format_args!(
                            "Ignoring NAME=\"\", as udev will not delete any network interfaces."
                        )));
                    }
                    self.check_value_format_and_warn(key, &value, false);
                }
                let t = if is_match {
                    T::MatchName
                } else {
                    T::AssignName
                };
                self.rule_line_add_token(t, token, &value, TokenData::None);
            }
            "ENV" => {
                let Some(attr) = attr.filter(|a| !a.is_empty()) else {
                    return Err(self.invalid_attr(key));
                };
                if token.op == Operator::Remove {
                    return Err(self.invalid_op(key));
                }
                assume_assign(
                    self,
                    token,
                    &[Operator::AssignFinal],
                    "'==', '!=', '=', or '+='",
                );
                if !is_match {
                    if !device_property_can_set(attr) {
                        return Err(self.invalid(format_args!(
                            "Invalid ENV attribute. '{attr}' cannot be set."
                        )));
                    }
                    self.check_value_format_and_warn(key, &value, false);
                }
                self.rule_line_add_token(
                    if is_match { T::MatchEnv } else { T::AssignEnv },
                    token,
                    &value,
                    data,
                );
            }
            "CONST" => {
                if !matches!(attr, Some("arch" | "virt" | "cvm")) {
                    return Err(self.invalid_attr(key));
                }
                if !is_match {
                    return Err(self.invalid_op(key));
                }
                self.rule_line_add_token(T::MatchConst, token, &value, data);
            }
            "TAG" => {
                assume_assign(
                    self,
                    token,
                    &[Operator::AssignFinal],
                    "'==', '!=', '=', or '+='",
                );
                if !is_match {
                    self.check_value_format_and_warn(key, &value, true);
                }
                let t = if is_match { T::MatchTag } else { T::AssignTag };
                self.rule_line_add_token(t, token, &value, TokenData::None);
            }
            "ATTR" | "SYSCTL" => {
                self.check_attr_format_and_warn(key, attr)?;
                if token.op == Operator::Remove {
                    return Err(self.invalid_op(key));
                }
                assume_assign(
                    self,
                    token,
                    &[Operator::Add, Operator::AssignFinal],
                    "'==', '!=', or '='",
                );
                if !is_match {
                    self.check_value_format_and_warn(key, &value, false);
                }
                let t = match (key, is_match) {
                    ("ATTR", true) => T::MatchAttr,
                    ("ATTR", false) => T::AssignAttr,
                    (_, true) => T::MatchSysctl,
                    (_, false) => T::AssignSysctl,
                };
                self.rule_line_add_token(t, token, &value, data);
            }
            "ATTRS" => {
                self.check_attr_format_and_warn(key, attr)?;
                if !is_match {
                    return Err(self.invalid_op(key));
                }
                if attr.is_some_and(|a| a.starts_with("device/")) {
                    self.warn(format_args!(
                        "'device' link may not be available in future kernels."
                    ));
                }
                if attr.is_some_and(|a| a.contains("../")) {
                    self.warn(format_args!(
                        "Direct reference to parent sysfs directory, may break in future kernels."
                    ));
                }
                self.rule_line_add_token(T::MatchParentsAttr, token, &value, data);
            }
            "TEST" => {
                let mode = attr.filter(|a| !a.is_empty()).map(|a| {
                    parse_mode(a).inspect_err(|e| {
                        self.log(ERROR, Some(*e), format_args!("Failed to parse mode '{a}'"));
                    })
                });
                let mode = mode.transpose()?;
                self.check_value_format_and_warn(key, &value, true);
                if !is_match {
                    return Err(self.invalid_op(key));
                }
                self.refuse_case_insensitive(token)?;
                self.rule_line_add_token(T::MatchTest, token, &value, TokenData::TestMode(mode));
            }
            "PROGRAM" => {
                self.check_value_format_and_warn(key, &value, true);
                if token.op == Operator::Remove {
                    return Err(self.invalid_op(key));
                }
                if !is_match {
                    token.op = Operator::Match;
                }
                self.refuse_case_insensitive(token)?;
                self.rule_line_add_token(T::MatchProgram, token, &value, TokenData::None);
            }
            "IMPORT" => self.parse_import(token, &value, is_match)?,
            "OPTIONS" => self.parse_options(token, &value, is_match)?,
            "OWNER" | "GROUP" => self.parse_owner_or_group(token, &value, is_match)?,
            "MODE" => {
                if is_match || token.op == Operator::Remove {
                    return Err(self.invalid_op(key));
                }
                assume_assign(self, token, &[Operator::Add], "'=' or ':='");
                if let Ok(mode) = parse_mode(&value) {
                    self.rule_line_add_token(T::AssignModeId, token, "", TokenData::Id(mode));
                } else {
                    self.check_value_format_and_warn(key, &value, true);
                    self.rule_line_add_token(T::AssignMode, token, &value, TokenData::None);
                }
            }
            "SECLABEL" => {
                if attr.is_none_or(str::is_empty) {
                    return Err(self.invalid_attr(key));
                }
                self.check_value_format_and_warn(key, &value, true);
                if is_match || token.op == Operator::Remove {
                    return Err(self.invalid_op(key));
                }
                assume_assign(self, token, &[Operator::AssignFinal], "'=' or '+='");
                self.rule_line_add_token(T::AssignSeclabel, token, &value, data);
            }
            "RUN" => {
                if is_match || token.op == Operator::Remove {
                    return Err(self.invalid_op(key));
                }
                self.check_value_format_and_warn(key, &value, true);
                match attr {
                    None | Some("program") => {
                        self.rule_line_add_token(T::RunProgram, token, &value, TokenData::None);
                    }
                    Some("builtin") => {
                        let cmd = udev_builtin_lookup(&value).ok_or_else(|| {
                            self.invalid(format_args!(
                                "Unknown builtin command '{value}', ignoring."
                            ))
                        })?;
                        self.rule_line_add_token(
                            T::RunBuiltin,
                            token,
                            &value,
                            TokenData::Builtin(cmd),
                        );
                    }
                    Some(_) => return Err(self.invalid_attr(key)),
                }
            }
            "GOTO" => {
                if token.op != Operator::Assign {
                    return Err(self.invalid_op(key));
                }
                if self.line.r#type.contains(LineType::HAS_GOTO) {
                    self.warn(format_args!(
                        "Contains multiple GOTO keys, ignoring GOTO=\"{value}\"."
                    ));
                    return Ok(());
                }
                self.line.goto_label = Some(value);
                self.line.r#type |= LineType::HAS_GOTO;
            }
            "LABEL" => {
                if token.op != Operator::Assign {
                    return Err(self.invalid_op(key));
                }
                if self.line.r#type.contains(LineType::HAS_LABEL) {
                    self.warn(format_args!(
                        "Contains multiple LABEL keys, ignoring LABEL=\"{}\".",
                        self.line.label.as_deref().unwrap_or_default()
                    ));
                }
                self.line.label = Some(value);
                self.line.r#type |= LineType::HAS_LABEL;
            }
            _ => return Err(self.invalid(format_args!("Invalid key '{key}'."))),
        }
        Ok(())
    }

    fn refuse_case_insensitive(&self, token: &RawToken) -> Result {
        if token.is_case_insensitive {
            return Err(self.invalid(format_args!("Invalid prefix 'i' for {}.", token.key)));
        }
        Ok(())
    }

    fn parse_import(&mut self, token: &mut RawToken, value: &str, is_match: bool) -> Result {
        use TokenType as T;
        let key = token.key;
        let Some(attr) = token.attr.filter(|a| !a.is_empty()) else {
            return Err(self.invalid_attr(key));
        };
        self.check_value_format_and_warn(key, value, true);
        if token.op == Operator::Remove {
            return Err(self.invalid_op(key));
        }
        if !is_match {
            token.op = Operator::Match;
        }
        self.refuse_case_insensitive(token)?;

        let (t, data) = match attr {
            "file" => (T::ImportFile, TokenData::None),
            "program" => match udev_builtin_lookup(value) {
                Some(cmd) => {
                    self.log(
                        LOG_DEBUG,
                        None,
                        format_args!(
                            "Found builtin command '{value}' for {key}, replacing attribute."
                        ),
                    );
                    (T::ImportBuiltin, TokenData::Builtin(cmd))
                }
                None => (T::ImportProgram, TokenData::None),
            },
            "builtin" => {
                let cmd = udev_builtin_lookup(value).ok_or_else(|| {
                    self.invalid(format_args!("Unknown builtin command: {value}"))
                })?;
                (T::ImportBuiltin, TokenData::Builtin(cmd))
            }
            "db" => (T::ImportDb, TokenData::None),
            "cmdline" => (T::ImportCmdline, TokenData::None),
            "parent" => (T::ImportParent, TokenData::None),
            _ => return Err(self.invalid_attr(key)),
        };
        self.rule_line_add_token(t, token, value, data);
        Ok(())
    }

    fn parse_options(&mut self, token: &mut RawToken, value: &str, is_match: bool) -> Result {
        use TokenType as T;
        if is_match || token.op == Operator::Remove {
            return Err(self.invalid_op(token.key));
        }
        if token.op == Operator::Add {
            token.op = Operator::Assign;
        }

        let (t, data) = match value {
            "dump" => (T::OptionsDump, TokenData::Format(FormatFlags::OFF)),
            "dump-json" => (T::OptionsDump, TokenData::Format(FormatFlags::NEWLINE)),
            "string_escape=none" => (T::OptionsStringEscapeNone, TokenData::None),
            "string_escape=replace" => (T::OptionsStringEscapeReplace, TokenData::None),
            "db_persist" => (T::OptionsDbPersist, TokenData::None),
            "watch" => (T::OptionsInotifyWatch, TokenData::Bool(true)),
            "nowatch" => (T::OptionsInotifyWatch, TokenData::Bool(false)),
            _ => {
                if let Some(node) = value.strip_prefix("static_node=") {
                    self.rule_line_add_token(T::OptionsStaticNode, token, node, TokenData::None);
                    return Ok(());
                }
                if let Some(priority) = value.strip_prefix("link_priority=") {
                    let priority = safe_atoi(priority).inspect_err(|e| {
                        self.log(
                            ERROR,
                            Some(*e),
                            format_args!("Failed to parse link priority '{priority}'"),
                        );
                    })?;
                    (T::OptionsDevlinkPriority, TokenData::Int(priority))
                } else if let Some(level) = value.strip_prefix("log_level=") {
                    let n = if level == "reset" {
                        Some(-1)
                    } else {
                        log_level_from_string(level)
                    };
                    let n = n.ok_or(Errno::EINVAL).inspect_err(|e| {
                        self.log(
                            ERROR,
                            Some(*e),
                            format_args!("Failed to parse log level '{level}'"),
                        );
                    })?;
                    (T::OptionsLogLevel, TokenData::Int(n))
                } else {
                    self.warn(format_args!(
                        "Invalid value for OPTIONS key, ignoring: '{value}'"
                    ));
                    return Ok(());
                }
            }
        };
        self.rule_line_add_token(t, token, "", data);
        Ok(())
    }

    fn parse_owner_or_group(
        &mut self,
        token: &mut RawToken,
        value: &str,
        is_match: bool,
    ) -> Result {
        use TokenType as T;
        let key = token.key;
        let is_owner = key == "OWNER";
        if is_match || token.op == Operator::Remove {
            return Err(self.invalid_op(key));
        }
        if token.op == Operator::Add {
            self.warn(format_args!(
                "{key} key takes '=' or ':=' operator, assuming '='."
            ));
            token.op = Operator::Assign;
        }

        let timing = self.rules.resolve_name_timing;
        if in_charset(value, DIGITS)
            || (timing == ResolveNameTiming::Early
                && rule_get_substitution_type(value) == SubstituteType::Plain)
        {
            let (t, id) = if is_owner {
                (T::AssignOwnerId, self.rule_resolve_user(value)?)
            } else {
                (T::AssignGroupId, self.rule_resolve_group(value)?)
            };
            self.rule_line_add_token(t, token, "", TokenData::Id(id));
        } else if timing != ResolveNameTiming::Never {
            self.check_value_format_and_warn(key, value, true);
            let t = if is_owner {
                T::AssignOwner
            } else {
                T::AssignGroup
            };
            self.rule_line_add_token(t, token, value, TokenData::None);
        } else if is_owner {
            self.log(
                LOG_DEBUG,
                None,
                format_args!("User name resolution is disabled, ignoring {key}=\"{value}\"."),
            );
        } else {
            self.log(
                LOG_DEBUG,
                None,
                format_args!("Resolving group name is disabled, ignoring GROUP=\"{value}\"."),
            );
        }
        Ok(())
    }
}

fn rule_get_substitution_type(s: &str) -> SubstituteType {
    if s.starts_with('[') {
        SubstituteType::Subsys
    } else if s.contains(['%', '$']) {
        SubstituteType::Format
    } else {
        SubstituteType::Plain
    }
}

/// Returns the operator and its length.
fn parse_operator(s: &str) -> Option<(Operator, usize)> {
    const OPERATORS: [(&str, Operator); 6] = [
        ("==", Operator::Match),
        ("!=", Operator::NoMatch),
        ("+=", Operator::Add),
        ("-=", Operator::Remove),
        ("=", Operator::Assign),
        (":=", Operator::AssignFinal),
    ];
    OPERATORS
        .iter()
        .find(|(text, _)| s.starts_with(text))
        .map(|(text, op)| (*op, text.len()))
}

/// Reads a value in double quotes. An `e` in front of them says that there are C escape sequences in it, an `i` that
/// it matches any case. Returns the value, what follows it, and whether there was an `i`.
pub fn udev_rule_parse_value(s: &str) -> Result<(String, &str, bool)> {
    let (mut is_escaped, mut is_case_insensitive) = (false, false);
    for c in s.chars().take(2).take_while(|c| *c != '"') {
        let flag = match c {
            'e' => &mut is_escaped,
            'i' => &mut is_case_insensitive,
            _ => return Err(Errno::EINVAL),
        };
        if std::mem::replace(flag, true) {
            return Err(Errno::EINVAL);
        }
    }
    let prefix = usize::from(is_escaped) + usize::from(is_case_insensitive);
    let s = s[prefix..].strip_prefix('"').ok_or(Errno::EINVAL)?;

    if !is_escaped {
        // Only \" is special.
        let mut value = String::new();
        let mut rest = s;
        loop {
            let i = rest.find(['"', '\\']).ok_or(Errno::EINVAL)?;
            value.push_str(&rest[..i]);
            rest = &rest[i..];
            if let Some(end) = rest.strip_prefix('"') {
                return Ok((value, end, is_case_insensitive));
            }
            let escaped_quote = rest.starts_with("\\\"");
            value.push(if escaped_quote { '"' } else { '\\' });
            rest = &rest[1 + usize::from(escaped_quote)..];
        }
    }

    let mut chars = s.char_indices();
    let end = loop {
        match chars.next().ok_or(Errno::EINVAL)? {
            (i, '"') => break i,
            (_, '\\') => {
                chars.next().ok_or(Errno::EINVAL)?;
            }
            _ => {}
        }
    };
    Ok((
        cunescape(&s[..end], UnescapeFlags::empty())?,
        &s[end + 1..],
        is_case_insensitive,
    ))
}

/// Takes one token off the start of `line`. `None` at its end.
fn parse_line<'a>(line: &mut &'a str) -> Result<Option<RawToken<'a>>> {
    let start = line.trim_start_matches(|c| is_space(c) || c == ',');
    if start.is_empty() {
        return Ok(None);
    }

    let is_end = |(i, c): (usize, char)| {
        is_space(c)
            || c == '='
            || c == '{'
            || ("+-!:".contains(c) && start[i + 1..].starts_with('='))
    };
    let key_end = start
        .char_indices()
        .find(|e| is_end(*e))
        .ok_or(Errno::EINVAL)?
        .0;
    let (key, mut rest) = start.split_at(key_end);
    let mut attr = None;
    if let Some(r) = rest.strip_prefix('{') {
        let (a, r) = r.split_once('}').ok_or(Errno::EINVAL)?;
        attr = Some(a);
        rest = r;
    }

    rest = skip_leading_whitespace(rest);
    let (op, len) = parse_operator(rest).ok_or(Errno::EINVAL)?;
    let (value, rest, is_case_insensitive) =
        udev_rule_parse_value(skip_leading_whitespace(&rest[len..]))?;
    *line = rest;
    let token_str = &start[..start.len() - rest.len()];
    Ok(Some(RawToken {
        key,
        attr,
        op,
        value,
        is_case_insensitive,
        token_str,
    }))
}

/// `None` for lines that are ignored.
fn rule_add_line(
    rules: &mut UdevRules,
    file: &UdevRuleFile,
    line: &str,
    line_number: u32,
    extra_checks: bool,
) -> Option<UdevRuleLine> {
    let mut parser = Parser {
        rules,
        file,
        line: UdevRuleLine {
            line_number,
            r#type: LineType::empty(),
            label: None,
            goto_label: None,
            goto_line: None,
            tokens: Vec::new(),
        },
    };
    let mut p = line;
    while !p.is_empty() {
        if extra_checks {
            check_token_delimiters(file, line_number, p, p.len() == line.len());
        }
        match parse_line(&mut p) {
            Err(e) => {
                parser.log(
                    ERROR,
                    Cause::Field(e),
                    format_args!("Invalid key/value pair, ignoring."),
                );
                return None;
            }
            Ok(None) => break,
            Ok(Some(mut token)) => parser.parse_token(&mut token).ok()?,
        }
    }

    if parser.line.r#type.is_empty() {
        parser.warn(format_args!("The line has no effect, ignoring."));
        return None;
    }
    let mut line = parser.line;
    if extra_checks {
        check_tokens_order(file, &line);
    }
    line.tokens.sort_by_key(|t| t.r#type);
    Some(line)
}

/// Links GOTOs to the lines with their labels.
fn rule_resolve_goto(file: &mut UdevRuleFile) {
    for i in 0..file.lines.len() {
        let line = &file.lines[i];
        if !line.r#type.contains(LineType::HAS_GOTO) {
            continue;
        }
        let number = line.line_number;
        let target = file.lines[i + 1..]
            .iter()
            .position(|l| l.label == line.goto_label)
            .map(|n| i + 1 + n);
        if let Some(target) = target {
            file.lines[target].r#type |= LineType::IS_REFERENCED;
            file.lines[i].goto_line = Some(target);
            continue;
        }

        let label = line.goto_label.as_deref().unwrap_or_default();
        file.log(
            number,
            ERROR,
            None,
            format_args!("GOTO=\"{label}\" has no matching label, ignoring."),
        );
        let line = &mut file.lines[i];
        line.r#type -= LineType::HAS_GOTO;
        line.goto_label = None;
        if (line.r#type - (LineType::HAS_LABEL | LineType::IS_REFERENCED)).is_empty() {
            // The indices of the others have to stay the same.
            line.tokens.clear();
            file.log(
                number,
                WARNING,
                None,
                format_args!("The line has no effect any more, dropping."),
            );
        }
    }
}

/// Reads a file and adds it to `rules`.
pub fn udev_rules_parse_file(
    rules: &mut UdevRules,
    c: &ConfFile,
    extra_checks: bool,
) -> Result<UdevRuleFileId> {
    let fd = c.fd.as_ref().ok_or(Errno::EBADF)?;
    let f = fd_reopen(fd.as_fd(), OFlag::O_RDONLY | OFlag::O_CLOEXEC).inspect_err(|e| {
        if !extra_checks {
            log_warning_errno!(*e, "Failed to open {}, ignoring", c.original_path);
        }
    })?;
    let mut f = BufReader::new(File::from(f));

    if let Some(st) = c.st {
        if rules.stats_by_path.contains_key(&c.original_path) {
            return Err(log_warning_errno!(
                Errno::EEXIST,
                "Failed to save stat for {}, ignoring",
                c.original_path
            ));
        }
        rules.stats_by_path.insert(c.original_path.clone(), st);
        stat_warn_permissions(&c.original_path, &st);
    }
    log_debug!("Reading rules file: {}", c.original_path);

    let mut file = UdevRuleFile {
        filename: c.original_path.clone(),
        issues: 0.into(),
        lines: Vec::new(),
    };

    let mut continuation: Option<String> = None;
    let (mut line_nr, mut current_line_nr) = (0, 0);
    let mut ignore_line = false;
    while let Some(buf) = read_line(&mut f, UDEV_LINE_SIZE)? {
        current_line_nr += 1;
        if continuation.is_none() {
            line_nr = current_line_nr;
        }

        let line = skip_leading_whitespace(&buf);
        // Comments are ignored regardless of line continuation.
        if line.starts_with('#') {
            continue;
        }

        let mut text = line.to_owned();
        if let Some(c) = &mut continuation
            && !ignore_line
        {
            ignore_line = c.len() + line.len() >= UDEV_LINE_SIZE;
            c.push_str(line);
            if !ignore_line {
                text.clone_from(c);
            }
        }

        if text.ends_with('\\') {
            if !ignore_line {
                text.pop();
                continuation = Some(text);
            }
            continue;
        }

        if ignore_line {
            file.log(
                line_nr,
                ERROR,
                None,
                format_args!("Line is too long, ignored."),
            );
        } else if !text.is_empty()
            && let Some(line) = rule_add_line(rules, &file, &text, line_nr, extra_checks)
        {
            file.lines.push(line);
        }
        continuation = None;
        ignore_line = false;
    }
    if continuation.is_some() {
        file.log(
            line_nr,
            ERROR,
            None,
            format_args!("Unexpected EOF after line continuation, line ignored."),
        );
    }

    rule_resolve_goto(&mut file);
    if extra_checks {
        for line in &file.lines {
            udev_check_rule_line(&file, line);
        }
    }

    rules.files.push(file);
    Ok(UdevRuleFileId(rules.files.len() - 1))
}

pub(super) const NOTICE: i32 = LOG_NOTICE;
