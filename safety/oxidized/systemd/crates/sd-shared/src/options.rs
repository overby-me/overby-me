//! Command line options, declared as a table that parsing, `--help` and
//! `--introspect-cli` share.
//!
//! An empty string stands for what upstream leaves NULL: no short or long form,
//! no argument, or an option that `--help` does not list.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};

use sd_basic::json::{Map, Value};
use sd_basic::log::{LOG_ERR, program_name};
use sd_basic::{Errno, Result};

use crate::format_table::{Cell, Table};
use crate::{log_error_synthetic, log_full_synthetic};

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct OptionFlags: u32 {
        /// The argument may be left out.
        const OPTIONAL_ARG = 1 << 0;
        /// Stands for positional arguments.
        const POSITIONAL_ENTRY = 1 << 1;
        /// Acts like "--" once it was seen.
        const STOPS_PARSING = 1 << 2;
        const NAMESPACE_MARKER = 1 << 3;
        const GROUP_MARKER = 1 << 4;
        /// Only a line in `--help`.
        const HELP_ENTRY = 1 << 5;
        /// The same, with the long form printed as it is.
        const HELP_ENTRY_VERBATIM = 1 << 6;
        /// Takes an argument although there is no name for it.
        const UNNAMED_ARG = 1 << 7;
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Opt {
    pub flags: OptionFlags,
    pub short_code: &'static str,
    pub long_code: &'static str,
    pub metavar: &'static str,
    pub data: usize,
    pub help: &'static str,
}

pub const fn option(
    short_code: &'static str,
    long_code: &'static str,
    metavar: &'static str,
    help: &'static str,
) -> Opt {
    Opt {
        flags: OptionFlags::empty(),
        short_code,
        long_code,
        metavar,
        data: 0,
        help,
    }
}

pub const fn option_long(
    long_code: &'static str,
    metavar: &'static str,
    help: &'static str,
) -> Opt {
    option("", long_code, metavar, help)
}

pub const fn option_short(
    short_code: &'static str,
    metavar: &'static str,
    help: &'static str,
) -> Opt {
    option(short_code, "", metavar, help)
}

/// Starts a named namespace. A program with more than one names all of them.
pub const fn option_namespace(name: &'static str) -> Opt {
    option_long(name, "", "").flags(OptionFlags::NAMESPACE_MARKER)
}

pub const fn option_group(name: &'static str) -> Opt {
    option_long(name, "", "").flags(OptionFlags::GROUP_MARKER)
}

pub const POSITIONAL: &str = "(positional)";

pub const fn option_positional() -> Opt {
    option_long(POSITIONAL, "", "").flags(OptionFlags::POSITIONAL_ENTRY)
}

pub const fn option_help_verbatim(synopsis: &'static str, help: &'static str) -> Opt {
    option_long(synopsis, "", help).flags(OptionFlags::HELP_ENTRY_VERBATIM)
}

pub const HELP: Opt = option("h", "help", "", "Show this help");
pub const VERSION: Opt = option_long("version", "", "Show package version");
pub const VERSION_WITH_V: Opt = option("V", "version", "", "Show package version");
pub const INTROSPECT_CLI: Opt = option_long("introspect-cli", "", "");
pub const NO_PAGER: Opt = option_long("no-pager", "", "Do not start a pager");
pub const NO_LEGEND: Opt = option_long("no-legend", "", "Do not show headers and footers");
pub const LOG_LEVEL: Opt = option_long(
    "log-level",
    "LEVEL",
    "Set log level (debug, info, notice, warning, err, crit, alert, emerg)",
);
pub const LOG_TARGET: Opt = option_long(
    "log-target",
    "TARGET",
    "Set log target (console, journal, journal-or-kmsg, kmsg, null)",
);
pub const LOG_COLOR: Opt = option_long("log-color", "BOOL", "Highlight important messages");
pub const LOG_LOCATION: Opt =
    option_long("log-location", "BOOL", "Include code location in messages");
pub const LOG_TIME: Opt = option_long("log-time", "BOOL", "Prefix messages with current time");
pub const CAT_CONFIG: Opt = option_long("cat-config", "", "Show configuration files");
pub const TLDR: Opt = option_long("tldr", "", "Show non-comment parts of configuration");
pub const NO_ASK_PASSWORD: Opt = option_long("no-ask-password", "", "Do not prompt for password");
pub const HOST: Opt = option("H", "host", "[USER@]HOST", "Operate on remote host");
pub const MACHINE: Opt = option("M", "machine", "CONTAINER", "Operate on local container");
pub const SYSTEM: Opt = option_long("system", "", "Operate in system mode");
pub const USER: Opt = option_long("user", "", "Operate in per-user mode");
pub const JSON: Opt = option_long(
    "json",
    "FORMAT",
    "Generate JSON output (pretty, short, or off)",
);
pub const LOWERCASE_J: Opt = option_short(
    "j",
    "",
    "Equivalent to --json=pretty (on TTY) or --json=short (otherwise)",
);
pub const ENTRY_TOKEN: Opt = option_long(
    "entry-token",
    "TOKEN",
    "Entry token to use for this installation (machine-id, os-id, os-image-id, auto, literal:…)",
);
pub const MAKE_ENTRY_DIRECTORY: Opt = option_long(
    "make-entry-directory",
    "BOOL|auto",
    "Create $BOOT/ENTRY-TOKEN/ directory",
);
pub const PRIVATE_KEY_SOURCE: Opt = option_long(
    "private-key-source",
    "SOURCE",
    "Specify how to use the private key (file, provider:PROVIDER, engine:ENGINE)",
);
pub const CERTIFICATE_SOURCE: Opt = option_long(
    "certificate-source",
    "SOURCE",
    "Specify how to interpret the certificate from --certificate=. Allows the certificate to be loaded from an \
     OpenSSL provider (file, provider:PROVIDER)",
);
pub const RESOLVE_NAMES: Opt = option(
    "N",
    "resolve-names",
    "MODE",
    "When to resolve users and groups (early, late, or never)",
);

pub const fn option_private_key(purpose: &'static str) -> Opt {
    option_long("private-key", "PATH|URI", purpose)
}

/// `help` is the purpose followed by ", or a provider-specific designation if
/// --certificate-source= is used".
pub const fn option_certificate(help: &'static str) -> Opt {
    option_long("certificate", "PATH|URI", help)
}

impl Opt {
    pub const fn flags(mut self, flags: OptionFlags) -> Self {
        self.flags = self.flags.union(flags);
        self
    }

    pub const fn optional_arg(self) -> Self {
        self.flags(OptionFlags::OPTIONAL_ARG)
    }

    pub const fn data(mut self, data: usize) -> Self {
        self.data = data;
        self
    }

    /// What `OptionParser::option_parse()` returns for it: the long form, or the
    /// letter of an option that has none.
    pub const fn name(&self) -> &'static str {
        if self.long_code.is_empty() {
            self.short_code
        } else {
            self.long_code
        }
    }

    fn takes_arg(&self) -> bool {
        !self.metavar.is_empty() || self.flags.contains(OptionFlags::UNNAMED_ARG)
    }

    fn arg_optional(&self) -> bool {
        self.takes_arg() && self.flags.contains(OptionFlags::OPTIONAL_ARG)
    }

    fn arg_required(&self) -> bool {
        self.takes_arg() && !self.flags.contains(OptionFlags::OPTIONAL_ARG)
    }

    pub fn is_metadata(&self) -> bool {
        self.flags.intersects(
            OptionFlags::NAMESPACE_MARKER
                | OptionFlags::GROUP_MARKER
                | OptionFlags::POSITIONAL_ENTRY
                | OptionFlags::HELP_ENTRY
                | OptionFlags::HELP_ENTRY_VERBATIM,
        )
    }

    /// `-s --long=METAVAR`, with `joiner` between the two forms.
    pub fn synopsis(&self, joiner: &str, show_metavar: bool) -> String {
        if self
            .flags
            .intersects(OptionFlags::HELP_ENTRY_VERBATIM | OptionFlags::POSITIONAL_ENTRY)
        {
            return self.long_code.to_string();
        }

        let mut s = String::new();
        if !self.short_code.is_empty() {
            s.push('-');
            s.push_str(self.short_code);
        }
        if show_metavar && self.takes_arg() && self.long_code.is_empty() {
            s.push(' ');
        } else if !self.short_code.is_empty() && !self.long_code.is_empty() {
            s.push_str(joiner);
        }
        if !self.long_code.is_empty() {
            s.push_str("--");
            s.push_str(self.long_code);
        }

        let need_eq = self.takes_arg() && !self.long_code.is_empty();
        if !show_metavar {
            if need_eq {
                s.push('=');
            }
            return s;
        }

        let quote = if self.metavar.contains(' ') { "'" } else { "" };
        let (open, close) = if self.arg_optional() {
            ("[", "]")
        } else {
            ("", "")
        };
        s.push_str(open);
        if need_eq {
            s.push('=');
        }
        s.push_str(quote);
        s.push_str(self.metavar);
        s.push_str(quote);
        s.push_str(close);
        s
    }

    fn build_json(&self, group: Option<&str>) -> Value {
        let mut names = Vec::new();
        if !self.short_code.is_empty() {
            names.push(format!("-{}", self.short_code));
        }
        if !self.long_code.is_empty() {
            names.push(format!("--{}", self.long_code));
        }
        let argument = if self.arg_required() {
            "required_argument"
        } else if self.arg_optional() {
            "optional_argument"
        } else {
            "no_argument"
        };

        let mut o = Map::new();
        o.insert("names".into(), names.into());
        o.insert("argument".into(), argument.into());
        if self.takes_arg() {
            o.insert("metavar".into(), self.metavar.into());
        }
        if !self.help.is_empty() {
            o.insert("help".into(), self.help.into());
        }
        if let Some(group) = group {
            o.insert("group".into(), vec![group].into());
        }
        o.into()
    }
}

/// Whether an option of `group` counts, `groups` being None for "all of them".
fn group_enabled(groups: Option<&[&str]>, group: Option<&str>) -> bool {
    groups.is_none_or(|groups| group.is_some_and(|g| groups.contains(&g)))
}

/// The options of a namespace, or of the part before the first one.
pub fn options_find_namespace<'a>(
    options: &'a [Opt],
    namespace: Option<&str>,
) -> Option<&'a [Opt]> {
    let start = match namespace {
        None => 0,
        Some(ns) => {
            1 + options.iter().position(|o| {
                o.flags.contains(OptionFlags::NAMESPACE_MARKER) && o.long_code == ns
            })?
        }
    };
    let options = &options[start..];
    let end = options
        .iter()
        .position(|o| o.flags.contains(OptionFlags::NAMESPACE_MARKER))
        .unwrap_or(options.len());
    Some(&options[..end])
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OptionParserMode {
    #[default]
    Normal,
    /// Options end at the first positional argument.
    StopAtFirstNonoption,
    /// Positional arguments are returned as `POSITIONAL`.
    ReturnPositionalArgs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Init,
    Running,
    /// After an option with STOPS_PARSING: eats one more "--", but nothing else.
    Stopping,
    Done,
    Failed,
}

/// getopt_long(), reordering the arguments the same way.
pub struct OptionParser {
    argv: Vec<OsString>,
    mode: OptionParserMode,
    namespace: Option<&'static str>,
    option_groups: Option<&'static [&'static str]>,
    log_level_shift: i32,
    all: &'static [Opt],

    options: &'static [Opt],
    state: State,
    optind: usize,
    /// Where we are in an argument with several short options, 0 if in none.
    short_option_offset: usize,
    /// Every option and its argument is to the left of this once we are done.
    positional_offset: usize,

    opt: Option<&'static Opt>,
    arg: Option<OsString>,
    arg_lossy: Option<String>,
}

impl OptionParser {
    pub fn new(options: &'static [Opt], argv: Vec<OsString>) -> Self {
        Self {
            argv,
            mode: OptionParserMode::Normal,
            namespace: None,
            option_groups: None,
            log_level_shift: 0,
            all: options,
            options: &[],
            state: State::Init,
            optind: 0,
            short_option_offset: 0,
            positional_offset: 0,
            opt: None,
            arg: None,
            arg_lossy: None,
        }
    }

    pub fn mode(mut self, mode: OptionParserMode) -> Self {
        self.mode = mode;
        self
    }

    /// Changes the mode while parsing, for programs where it depends on the verb.
    pub fn set_mode(&mut self, mode: OptionParserMode) {
        self.mode = mode;
    }

    /// Ends the parsing: what follows is for somebody else, and is in `args()` as it is.
    pub fn stop(&mut self) {
        self.state = State::Done;
    }

    pub fn namespace(mut self, namespace: &'static str) -> Self {
        self.namespace = Some(namespace);
        self
    }

    /// Only look at options in these groups.
    pub fn option_groups(mut self, groups: Option<&'static [&'static str]>) -> Self {
        self.option_groups = groups;
        self
    }

    /// Added to LOG_ERR for the messages the parser logs.
    pub fn log_level_shift(mut self, shift: i32) -> Self {
        self.log_level_shift = shift;
        self
    }

    fn fail(&mut self, message: std::fmt::Arguments) -> Errno {
        self.state = State::Failed;
        let progname = program_name();
        log_full_synthetic!(
            LOG_ERR + self.log_level_shift,
            Errno::EINVAL,
            "{progname}: {message}"
        )
    }

    fn enabled(&self) -> impl Iterator<Item = &'static Opt> + use<> {
        let groups = self.option_groups;
        let mut group = None;
        self.options.iter().filter(move |o| {
            if o.flags.contains(OptionFlags::GROUP_MARKER) {
                group = Some(o.long_code);
            }
            group_enabled(groups, group)
        })
    }

    /// Move argv[source] before argv[positional_offset].
    fn shift_arg(&mut self) {
        self.argv[self.positional_offset..=self.optind].rotate_right(1);
        self.positional_offset += 1;
        self.optind += 1;
    }

    fn done(&mut self) -> Result<Option<&'static str>> {
        self.state = State::Done;
        self.opt = None;
        self.set_arg(None);
        Ok(None)
    }

    fn set_arg(&mut self, arg: Option<OsString>) {
        self.arg_lossy = arg.as_ref().map(|a| a.to_string_lossy().into_owned());
        self.arg = arg;
    }

    /// The name of the next option, or None after the last one.
    ///
    /// # Panics
    /// If there is no such namespace, or positional arguments are asked for without an entry for them.
    #[expect(
        clippy::expect_used,
        reason = "C asserts all three, it takes a mistake in the table of options"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "mirrors option_parse(), which is twice as long"
    )]
    pub fn option_parse(&mut self) -> Result<Option<&'static str>> {
        match self.state {
            State::Init => {
                if self.argv.is_empty() {
                    self.state = State::Failed;
                    return Err(log_full_synthetic!(
                        LOG_ERR + self.log_level_shift,
                        Errno::EUCLEAN,
                        "argv cannot be empty"
                    ));
                }
                self.options = options_find_namespace(self.all, self.namespace)
                    .expect("the namespace is declared");
                self.optind = 1;
                self.positional_offset = 1;
                self.state = State::Running;
            }
            State::Running | State::Stopping => {}
            State::Done => return self.done(),
            State::Failed => {
                return Err(log_full_synthetic!(
                    LOG_ERR + self.log_level_shift,
                    Errno::ESTALE,
                    "Option parser failed before, refusing."
                ));
            }
        }

        let mut optname = String::new();
        let mut optval: Option<OsString> = None;
        let mut option: Option<&'static Opt> = None;
        let mut positional = false;

        if self.short_option_offset == 0 {
            loop {
                let Some(arg) = self.argv.get(self.optind).map(|a| a.as_bytes()) else {
                    return self.done();
                };
                if arg == b"--" {
                    self.shift_arg();
                    return self.done();
                }
                if self.state == State::Stopping {
                    return self.done();
                }
                if arg.len() > 1 && arg[0] == b'-' {
                    break;
                }
                match self.mode {
                    OptionParserMode::StopAtFirstNonoption => return self.done(),
                    OptionParserMode::ReturnPositionalArgs => {
                        positional = true;
                        break;
                    }
                    OptionParserMode::Normal => self.optind += 1,
                }
            }

            let arg = self.argv[self.optind].as_bytes().to_vec();
            if positional {
                optval = Some(OsString::from_vec(arg));
                option = Some(
                    self.enabled()
                        .find(|o| o.flags.contains(OptionFlags::POSITIONAL_ENTRY))
                        .expect("option_positional() is declared"),
                );
            } else if arg[1] == b'-' {
                let name = match arg.iter().position(|b| *b == b'=') {
                    Some(eq) => {
                        optval = Some(OsString::from_vec(arg[eq + 1..].to_vec()));
                        &arg[..eq]
                    }
                    None => &arg[..],
                };
                optname = String::from_utf8_lossy(name).into_owned();
                // An empty name would be a prefix of every option.
                if optname.len() == 2 {
                    return Err(self.fail(format_args!("unrecognized option '{optname}'")));
                }

                let matches: Vec<&'static Opt> = self
                    .enabled()
                    .filter(|o| {
                        !o.is_metadata()
                            && !o.long_code.is_empty()
                            && o.long_code.starts_with(&optname[2..])
                    })
                    .collect();
                option = match (
                    matches.iter().find(|o| o.long_code == &optname[2..]),
                    &matches[..],
                ) {
                    (Some(exact), _) => Some(exact),
                    (None, []) => {
                        return Err(self.fail(format_args!("unrecognized option '{optname}'")));
                    }
                    (None, [one]) => Some(one),
                    (None, _) => {
                        let list = matches
                            .iter()
                            .map(|o| format!("--{}", o.long_code))
                            .collect::<Vec<_>>();
                        return Err(self.fail(format_args!(
                            "option '{optname}' is ambiguous; possibilities: {}",
                            list.join(", ")
                        )));
                    }
                };
            } else {
                self.short_option_offset = 1;
            }
        }

        if self.short_option_offset > 0 {
            let arg = self.argv[self.optind].as_bytes().to_vec();
            let optchar = arg[self.short_option_offset];
            optname = format!("-{}", String::from_utf8_lossy(&[optchar]));
            let Some(o) = self
                .enabled()
                .find(|o| !o.is_metadata() && o.short_code.as_bytes() == [optchar])
            else {
                return Err(self.fail(format_args!("unrecognized option '{optname}'")));
            };

            let rest = &arg[self.short_option_offset + 1..];
            if rest.is_empty() {
                self.short_option_offset = 0;
            } else if o.takes_arg() {
                optval = Some(OsString::from_vec(rest.to_vec()));
                self.short_option_offset = 0;
            } else {
                self.short_option_offset += 1;
            }
            option = Some(o);
        }

        let option = option.expect("one of the branches above found it");
        let mut separate_optval = false;

        if !positional && optval.is_some() && !option.takes_arg() {
            return Err(self.fail(format_args!("option '{optname}' doesn't allow an argument")));
        }
        if !positional && optval.is_none() && option.arg_required() {
            let Some(next) = self.argv.get(self.optind + 1) else {
                return Err(self.fail(format_args!("option '{optname}' requires an argument")));
            };
            optval = Some(next.clone());
            separate_optval = true;
        }

        if self.short_option_offset == 0 {
            self.shift_arg();
            if separate_optval {
                self.shift_arg();
            }
        }

        if option.flags.contains(OptionFlags::STOPS_PARSING) {
            self.state = State::Stopping;
        }

        self.opt = Some(option);
        self.set_arg(optval);
        Ok(Some(option.name()))
    }

    /// The option that was just returned.
    ///
    /// # Panics
    /// If `option_parse()` did not return one, where C crashes as well.
    #[expect(clippy::expect_used, reason = "a mistake in the calling program")]
    pub fn opt(&self) -> &'static Opt {
        self.opt.expect("option_parse() returned an option")
    }

    /// Its argument, for an option that requires one.
    ///
    /// # Panics
    /// If the option has no argument.
    #[expect(
        clippy::expect_used,
        reason = "option_parse() has refused an option without the argument it requires"
    )]
    pub fn arg(&self) -> &str {
        self.arg_lossy
            .as_deref()
            .expect("the option takes an argument")
    }

    pub fn optional_arg(&self) -> Option<&str> {
        self.arg_lossy.as_deref()
    }

    /// Like `arg()`, for file names and the like.
    ///
    /// # Panics
    /// If the option has no argument.
    #[expect(
        clippy::expect_used,
        reason = "option_parse() has refused an option without the argument it requires"
    )]
    pub fn arg_os(&self) -> &std::ffi::OsStr {
        self.arg.as_deref().expect("the option takes an argument")
    }

    /// The next argument while still parsing, whatever it is.
    pub fn peek_next_arg(&self) -> Option<String> {
        self.argv
            .get(self.optind)
            .map(|a| a.to_string_lossy().into_owned())
    }

    /// The same, and it will not be looked at as an option.
    pub fn consume_next_arg(&mut self) -> Option<String> {
        let arg = self.peek_next_arg()?;
        self.shift_arg();
        Some(arg)
    }

    /// The positional arguments, valid after the last option.
    ///
    /// # Panics
    /// Before that.
    pub fn args_os(&self) -> &[OsString] {
        assert_eq!(self.state, State::Done, "there may be more options");
        &self.argv[self.positional_offset..]
    }

    pub fn args(&self) -> Vec<String> {
        self.args_os()
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// All arguments, options first, as far as they were parsed.
    pub fn into_argv(self) -> Vec<OsString> {
        self.argv
    }

    pub fn n_args(&self) -> usize {
        self.args_os().len()
    }
}

/// The help table of the group that `options` starts with, its name, and the
/// number of entries it spans. No table if `option_groups` leaves it out.
pub fn options_get_help_table_group(
    options: &[Opt],
    option_groups: Option<&[&str]>,
) -> (Option<Table>, Option<&'static str>, usize) {
    let marker = options[0].flags.contains(OptionFlags::GROUP_MARKER);
    let group = marker.then_some(options[0].long_code);
    let rest = &options[marker as usize..];
    let n = rest
        .iter()
        .position(|o| {
            o.flags
                .intersects(OptionFlags::NAMESPACE_MARKER | OptionFlags::GROUP_MARKER)
        })
        .unwrap_or(rest.len());

    let table = group_enabled(option_groups, group).then(|| {
        let mut table = Table::new(&["names", "help"]);
        for opt in rest[..n].iter().filter(|o| !o.help.is_empty()) {
            let shift_left =
                !opt.short_code.is_empty() || opt.flags.contains(OptionFlags::HELP_ENTRY_VERBATIM);
            table.add(Cell::string(format!(
                "{}{}",
                if shift_left { "  " } else { "     " },
                opt.synopsis(" ", true)
            )));
            table.add(Cell::strv_wrapped(opt.help.split_whitespace()));
        }
        table.set_header(false);
        table
    });
    (table, group, n + marker as usize)
}

/// The introspection objects of a namespace, None if it defines no options.
pub fn options_build_json(
    options: &[Opt],
    namespace: Option<&str>,
    option_groups: Option<&[&str]>,
) -> Result<Option<Value>> {
    let Some(options) = options_find_namespace(options, namespace) else {
        return Err(log_error_synthetic!(
            Errno::EUCLEAN,
            "Option namespace {} not found.",
            namespace.unwrap_or("(unnamed)")
        ));
    };

    let mut group = None;
    let mut array = Vec::new();
    for opt in options {
        if opt.flags.contains(OptionFlags::GROUP_MARKER) {
            group = Some(opt.long_code);
        } else if !opt.is_metadata() && group_enabled(option_groups, group) {
            array.push(opt.build_json(group));
        }
    }
    Ok((!array.is_empty()).then_some(Value::from(array)))
}

#[cfg(test)]
mod tests {
    use super::OptionParserMode::{Normal, StopAtFirstNonoption};
    use super::*;

    const fn optional(short: &'static str, long: &'static str, metavar: &'static str) -> Opt {
        option(short, long, metavar, "").optional_arg()
    }

    static BASIC: [Opt; 12] = [
        option("h", "help", "", ""),
        option_long("version", "", ""),
        option("r", "required1", "ARG", ""),
        option_long("required2", "ARG", ""),
        optional("o", "optional1", "ARG"),
        optional("", "optional2", "ARG"),
        option_namespace("NS2"),
        option("h", "help2", "", ""),
        option_long("version2", "", ""),
        option_namespace("NS3"),
        option("h", "help3", "", ""),
        option_long("version3", "", ""),
    ];

    type Parsed = (Vec<(&'static str, Option<String>)>, Vec<String>);

    fn parse(
        options: &'static [Opt],
        args: &[&str],
        mode: OptionParserMode,
        namespace: Option<&'static str>,
    ) -> Result<Parsed> {
        let argv = std::iter::once("arg0")
            .chain(args.iter().copied())
            .map(Into::into)
            .collect();
        let mut p = OptionParser::new(options, argv).mode(mode);
        p.namespace = namespace;
        let mut seen = Vec::new();
        while let Some(name) = p.option_parse()? {
            seen.push((name, p.optional_arg().map(str::to_string)));
        }
        Ok((seen, p.args()))
    }

    /// `expected` lists options as "name" or "name=argument".
    #[track_caller]
    fn check(
        options: &'static [Opt],
        args: &str,
        expected: &str,
        rest: &str,
        mode: OptionParserMode,
    ) {
        let (seen, remaining) = parse(
            options,
            &args.split_whitespace().collect::<Vec<_>>(),
            mode,
            None,
        )
        .unwrap();
        let seen: Vec<String> = seen
            .into_iter()
            .map(|(n, a)| a.map_or(n.to_string(), |a| format!("{n}={a}")))
            .collect();
        assert_eq!(seen.join(" "), expected, "options of: {args}");
        assert_eq!(remaining.join(" "), rest, "positional arguments of: {args}");
    }

    // The vectors of test-options.c.
    #[test]
    fn option_parse() {
        for (args, expected, rest) in [
            ("", "", ""),
            (
                "string1 string2 string3 string4",
                "",
                "string1 string2 string3 string4",
            ),
            (
                "-- string1 --help -h string4",
                "",
                "string1 --help -h string4",
            ),
            (
                "string1 string2 -- -- string4",
                "",
                "string1 string2 -- string4",
            ),
            (
                "string1 string2 string3 string4 --",
                "",
                "string1 string2 string3 string4",
            ),
            ("--help", "help", ""),
            ("string1 --help string2", "help", "string1 string2"),
            ("-h", "help", ""),
            ("--help string1 string2", "help", "string1 string2"),
            (
                "string1 string2 -h string3 string4",
                "help",
                "string1 string2 string3 string4",
            ),
            (
                "string1 string2 string3 string4 -h",
                "help",
                "string1 string2 string3 string4",
            ),
            ("--required1 reqarg1", "required1=reqarg1", ""),
            ("-r reqarg1", "required1=reqarg1", ""),
            (
                "string1 string2 -r reqarg1",
                "required1=reqarg1",
                "string1 string2",
            ),
            ("--optional1 string1", "optional1", "string1"),
            ("-ooptarg1", "optional1=optarg1", ""),
            ("-o string1", "optional1", "string1"),
            (
                "string1 --help --version string2 --required1 reqarg1 --required2 reqarg2 --required1=reqarg3 \
                 --required2=reqarg4 string3 --optional1 string4 --optional2 string5 --optional1=optarg1 \
                 --optional2=optarg2 -h -r reqarg5 -rreqarg6 -ooptarg3 -o string6 -o -h -o --help string7 \
                 -hooptarg4 -hrreqarg6 -- --help --required1 --optional1",
                "help version required1=reqarg1 required2=reqarg2 required1=reqarg3 required2=reqarg4 optional1 \
                 optional2 optional1=optarg1 optional2=optarg2 help required1=reqarg5 required1=reqarg6 \
                 optional1=optarg3 optional1 optional1 help optional1 help help optional1=optarg4 help \
                 required1=reqarg6",
                "string1 string2 string3 string4 string5 string6 string7 --help --required1 --optional1",
            ),
        ] {
            check(&BASIC, args, expected, rest, Normal);
        }
        check(
            &BASIC,
            "--help string1 --help",
            "help",
            "string1 --help",
            StopAtFirstNonoption,
        );
        check(
            &BASIC,
            "string1 string2 -r reqarg1",
            "",
            "string1 string2 -r reqarg1",
            StopAtFirstNonoption,
        );
        check(
            &BASIC,
            "--optional1=optarg1",
            "optional1=optarg1",
            "",
            StopAtFirstNonoption,
        );
    }

    #[test]
    fn namespaces_only_know_their_own_options() {
        for (ns, help, version) in [("NS2", "help2", "version2"), ("NS3", "help3", "version3")] {
            let (long, long_version) = (format!("--{help}"), format!("--{version}"));
            let (seen, rest) = parse(
                &BASIC,
                &["-h", &long, &long_version, "string1"],
                Normal,
                Some(ns),
            )
            .unwrap();
            assert_eq!(
                seen.iter().map(|s| s.0).collect::<Vec<_>>(),
                [help, help, version]
            );
            assert_eq!(rest, ["string1"]);
            assert!(parse(&BASIC, &["--required1", "x"], Normal, Some(ns)).is_err());
        }
    }

    #[test]
    fn option_stops_parsing() {
        static OPTIONS: [Opt; 4] = [
            option("h", "help", "", ""),
            option_long("version", "", ""),
            option("r", "required", "ARG", ""),
            option_long("exec", "", "").flags(OptionFlags::STOPS_PARSING),
        ];
        for (args, expected, rest) in [
            ("--exec --help foo", "exec", "--help foo"),
            ("--help --exec --version bar", "help exec", "--version bar"),
            ("--exec", "exec", ""),
            (
                "pos1 --exec --help --required val",
                "exec",
                "pos1 --help --required val",
            ),
            ("--exec -- --help", "exec", "--help"),
            ("-- --exec --help", "", "--exec --help"),
            (
                "--help -r val1 --exec -h --required val2",
                "help required=val1 exec",
                "-h --required val2",
            ),
        ] {
            check(&OPTIONS, args, expected, rest, Normal);
        }
    }

    #[test]
    fn group_markers_are_no_options() {
        static OPTIONS: [Opt; 6] = [
            option("h", "help", "", ""),
            option_long("version", "", ""),
            option_group("AdvancedGroup"),
            option_long("debug", "", ""),
            option_long("Advance", "", ""),
            option_long("defilbrilate", "", ""),
        ];
        check(&OPTIONS, "--help --debug", "help debug", "", Normal);
        check(&OPTIONS, "--debug --version", "debug version", "", Normal);
        check(&OPTIONS, "--Advance --Advan", "Advance Advance", "", Normal);
        for bad in ["--AdvancedGroup", "--AdvancedGroup=2", "--Advanced", "--de"] {
            assert_eq!(
                parse(&OPTIONS, &[bad], Normal, None),
                Err(Errno::EINVAL),
                "{bad}"
            );
        }
    }

    #[test]
    fn option_optional_arg() {
        static OPTIONS: [Opt; 2] = [optional("o", "output", "FILE"), option("h", "help", "", "")];
        for (args, expected, rest) in [
            ("--output=foo.txt", "output=foo.txt", ""),
            ("--output foo.txt", "output", "foo.txt"),
            ("-ofoo.txt", "output=foo.txt", ""),
            ("-o foo.txt", "output", "foo.txt"),
            ("--output", "output", ""),
            ("--help --output=bar --help", "help output=bar help", ""),
            ("-ho pos1", "help output", "pos1"),
            ("-hobar", "help output=bar", ""),
        ] {
            check(&OPTIONS, args, expected, rest, Normal);
        }
    }

    #[test]
    fn option_parsing_stops_at_second_nonoption() {
        static OPTIONS: [Opt; 7] = [
            option_short("a", "", ""),
            option_short("b", "", ""),
            option_short("c", "", ""),
            option_short("d", "", ""),
            option_short("e", "", ""),
            option_short("f", "", ""),
            option_positional(),
        ];
        for (args, n_options, n_verbs, rest) in [
            ("-a -b unit-shell -c -d name -e -f", 4, 1, "name -e -f"),
            ("-a -b other-verb -c -d name -e -f", 6, 1, "name"),
            ("-a -b -c -d -e", 5, 0, ""),
        ] {
            let argv = std::iter::once("systemd-analyze")
                .chain(args.split(' '))
                .map(Into::into)
                .collect();
            let mut p =
                OptionParser::new(&OPTIONS, argv).mode(OptionParserMode::ReturnPositionalArgs);
            let mut seen = (0, 0);
            while let Some(name) = p.option_parse().unwrap() {
                if name == POSITIONAL {
                    seen.1 += 1;
                    p.set_mode(if p.arg() == "unit-shell" {
                        StopAtFirstNonoption
                    } else {
                        Normal
                    });
                } else {
                    seen.0 += 1;
                }
            }
            assert_eq!(
                (seen, p.args().join(" ").as_str()),
                ((n_options, n_verbs), rest),
                "{args}"
            );
        }
    }

    #[test]
    fn a_failed_parser_stays_failed() {
        let mut p = OptionParser::new(
            &BASIC,
            vec!["arg0".into(), "--nope".into(), "--help".into()],
        );
        assert_eq!(p.option_parse(), Err(Errno::EINVAL));
        assert_eq!(p.option_parse(), Err(Errno::ESTALE));
    }
}
