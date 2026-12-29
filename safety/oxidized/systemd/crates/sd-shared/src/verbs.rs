//! The commands of a program as a table that dispatching, `--help` and
//! `--introspect-cli` share.

use sd_basic::parse_util::parse_boolean;
use sd_basic::strv::strv_find_closest;
use sd_basic::virt::running_in_chroot;
use sd_basic::{Errno, Result, log_debug, log_error_errno, log_info};
use sd_varlink::json::{self, FormatFlags, Map, Value};

use crate::ansi_color::{
    ansi_add_italics, ansi_grey, ansi_highlight, ansi_highlight_red, ansi_normal, ansi_underline,
};
use crate::build::{PROJECT_VERSION_FULL, SYSTEMD_FEATURES};
use crate::format_table::{Cell, Table, table_sync_all_column_widths};
use crate::log_error_synthetic;
use crate::options::{
    Opt, OptionParser, options_build_json, options_find_namespace, options_get_help_table_group,
};
use crate::pager::{PagerFlags, pager_open};
use crate::pretty_print::terminal_urlify_man;
use sd_basic::terminal_util::columns;

/// As a number of arguments, which count the verb itself: no limit.
pub const VERB_ANY: u32 = u32::MAX;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct CommandFlags: u32 {
        /// Do not align the help of verbs with that of options.
        const HELP_SEPARATE = 1 << 0;
        /// Consecutive commands with this flag share the verbs that follow.
        const VERBS_SHARED = 1 << 1;
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct VerbFlags: u32 {
        /// What runs if no verb is specified.
        const DEFAULT = 1 << 0;
        /// Does nothing in a chroot or offline.
        const ONLINE_ONLY = 1 << 1;
        /// Always needs an option.
        const OPTION_REQUIRED = 1 << 2;
        /// Not listed in the help.
        const DEPRECATED = 1 << 5;
    }
}

/// A name the program can be invoked as.
#[derive(Clone, Copy, Debug)]
pub struct CommandDescription {
    /// The main name, then aliases.
    pub names: &'static [&'static str],
    pub abstract_: &'static str,
    /// Specifications of the positional arguments.
    pub argspec: &'static [&'static str],
    pub footer: &'static str,
    pub man_pages: &'static [&'static str],
    pub option_namespace: Option<&'static str>,
    pub option_groups: Option<&'static [&'static str]>,
    pub flags: CommandFlags,
}

impl CommandDescription {
    pub const EMPTY: Self = Self {
        names: &[],
        abstract_: "",
        argspec: &[],
        footer: "",
        man_pages: &[],
        option_namespace: None,
        option_groups: None,
        flags: CommandFlags::empty(),
    };
}

pub type VerbFunc<C> = fn(args: &[String], data: usize, context: &mut C) -> Result<i32>;

pub struct Verb<C: 'static> {
    pub verb: &'static str,
    pub min_args: u32,
    pub max_args: u32,
    pub flags: VerbFlags,
    pub dispatch: VerbFunc<C>,
    pub data: usize,
    pub argspec: &'static [&'static str],
    pub help: &'static str,
    pub footer: &'static str,
    /// The namespace of the options that only this verb takes.
    pub option_namespace: Option<&'static str>,
}

/// An entry of the table. Verbs belong to the closest command before them.
pub enum Item<C: 'static> {
    Command(CommandDescription),
    Group(&'static str),
    Verb(Verb<C>),
}

pub const fn command<C>(description: CommandDescription) -> Item<C> {
    Item::Command(description)
}

pub const fn verb_group<C>(name: &'static str) -> Item<C> {
    Item::Group(name)
}

pub const fn verb<C>(
    dispatch: VerbFunc<C>,
    verb: &'static str,
    argspec: &'static [&'static str],
    min_args: u32,
    max_args: u32,
    flags: VerbFlags,
    help: &'static str,
) -> Item<C> {
    Item::Verb(Verb {
        verb,
        min_args,
        max_args,
        flags,
        dispatch,
        data: 0,
        argspec,
        help,
        footer: "",
        option_namespace: None,
    })
}

pub const fn verb_noarg<C>(
    dispatch: VerbFunc<C>,
    name: &'static str,
    help: &'static str,
) -> Item<C> {
    verb(dispatch, name, &[], VERB_ANY, 1, VerbFlags::empty(), help)
}

pub const fn verb_default_noarg<C>(
    dispatch: VerbFunc<C>,
    name: &'static str,
    help: &'static str,
) -> Item<C> {
    verb(dispatch, name, &[], VERB_ANY, 1, VerbFlags::DEFAULT, help)
}

impl<C> Item<C> {
    pub const fn data(mut self, data: usize) -> Self {
        if let Item::Verb(v) = &mut self {
            v.data = data;
        }
        self
    }

    pub const fn footer(mut self, footer: &'static str) -> Self {
        if let Item::Verb(v) = &mut self {
            v.footer = footer;
        }
        self
    }

    pub const fn option_namespace(mut self, namespace: &'static str) -> Self {
        if let Item::Verb(v) = &mut self {
            v.option_namespace = Some(namespace);
        }
        self
    }
}

pub fn running_in_chroot_or_offline() -> bool {
    match std::env::var("SYSTEMD_OFFLINE").map(|e| parse_boolean(&e)) {
        Ok(Ok(b)) => return b,
        Ok(Err(e)) => {
            sd_basic::log_debug_errno!(e, "Failed to parse $SYSTEMD_OFFLINE, ignoring");
        }
        Err(_) => {}
    }
    running_in_chroot().unwrap_or_else(|e| {
        sd_basic::log_debug_errno!(
            e,
            "Failed to check if we're running in chroot, assuming not"
        );
        false
    })
}

pub fn should_bypass(env_prefix: &str) -> bool {
    let env = format!("{env_prefix}_BYPASS");
    match std::env::var(&env).map(|e| parse_boolean(&e)) {
        Ok(Ok(true)) => {
            log_debug!("${env} is enabled, skipping execution.");
            true
        }
        Ok(Err(e)) => {
            sd_basic::log_debug_errno!(e, "Failed to parse ${env}, assuming no");
            false
        }
        _ => false,
    }
}

const VERB_SYNOPSIS_WIDTH_SANE: usize = 25;

/// The part after the first space beyond `max_width`, or else after the last one.
fn find_point_to_break(s: &str, max_width: usize) -> Option<usize> {
    if s.len() <= max_width {
        return None;
    }
    let b = s.as_bytes();
    let p = b[max_width..]
        .iter()
        .position(|c| *c == b' ')
        .map(|p| p + max_width);
    p.or_else(|| b.iter().rposition(|c| *c == b' '))
        .map(|p| p + 1)
}

fn verb_add_help_one<C>(table: &mut Table, verb: &Verb<C>) {
    let default = verb.flags.contains(VerbFlags::DEFAULT);
    let (open, close) = if default { ("[", "]") } else { ("", "") };
    let suffix = if verb.flags.contains(VerbFlags::OPTION_REQUIRED) {
        " OPTION"
    } else {
        ""
    };

    let line = |spec: Option<&str>| {
        let spec = spec.map(|s| format!(" {s}")).unwrap_or_default();
        let s = format!("  {open}{}{spec}{close}{suffix}", verb.verb);
        // A synopsis that is split up looks silly on a wide terminal.
        if columns() as usize >= VERB_SYNOPSIS_WIDTH_SANE * 4 {
            return s;
        }
        let Some(p) = find_point_to_break(&s, VERB_SYNOPSIS_WIDTH_SANE) else {
            return s;
        };
        let (first, rest) = s.split_at(p);
        match find_point_to_break(rest, VERB_SYNOPSIS_WIDTH_SANE - 4) {
            Some(p) => format!("{first}\n    {}\n    {}", &rest[..p], &rest[p..]),
            None => format!("{first}\n    {rest}"),
        }
    };
    let cell = match verb.argspec {
        [] => line(None),
        specs => specs
            .iter()
            .map(|s| line(Some(s)))
            .collect::<Vec<_>>()
            .join("\n"),
    };
    table.add(Cell::string(cell));
    table.add(Cell::strv_wrapped(verb.help.split_whitespace()));
}

/// Prints text wrapped to 80 columns, preceded by an empty line.
fn print_wrapped(text: &str, ansi_seq: &str) -> Result {
    if text.is_empty() {
        return Ok(());
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let lines = sd_basic::strv::strv_rebreak_lines(&lines, columns().min(80) as usize)?;
    println!();
    for line in lines {
        if ansi_seq.is_empty() {
            println!("{line}");
        } else {
            println!("{ansi_seq}{line}{}", ansi_normal());
        }
    }
    Ok(())
}

fn print_man_links(pages: &[&str]) {
    for page in pages {
        println!(
            "\nSee the {} for details.",
            terminal_urlify_man(page, None, " man page")
        );
    }
}

/// What the program was invoked as, which a wrapper can override.
pub fn invoked_as() -> String {
    match std::env::var("SYSTEMD_INVOKED_AS") {
        Ok(e) if !e.is_empty() && !nix::unistd::geteuid().ne(&nix::unistd::getuid()) => e
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_string(),
        _ => sd_basic::log::program_name(),
    }
}

fn help_cmdline(arguments: &str) {
    println!(
        "{}>{} {} {arguments}",
        ansi_grey(),
        ansi_normal(),
        invoked_as()
    );
}

pub fn help_section(title: &str) {
    println!("\n{}{title}:{}", ansi_underline(), ansi_normal());
}

/// Everything there is to know about the command line of a program.
pub struct Cli<C: 'static> {
    pub items: &'static [Item<C>],
    pub options: &'static [Opt],
}

impl<C> Cli<C> {
    pub fn option_parser(&self, argv: Vec<std::ffi::OsString>) -> OptionParser {
        OptionParser::new(self.options, argv)
    }

    pub fn verbs(&self) -> impl Iterator<Item = &'static Verb<C>> {
        self.items
            .iter()
            .filter_map(|i| if let Item::Verb(v) = i { Some(v) } else { None })
    }

    pub fn find_verb(&self, name: Option<&str>) -> Option<&'static Verb<C>> {
        self.verbs().find(|v| match name {
            Some(name) => v.verb == name,
            None => v.flags.contains(VerbFlags::DEFAULT),
        })
    }

    fn find_command_index(
        &self,
        name: Option<&str>,
    ) -> Option<(usize, &'static CommandDescription)> {
        self.items
            .iter()
            .enumerate()
            .find_map(|(i, item)| match item {
                Item::Command(cmd) if name.is_none_or(|n| cmd.names.contains(&n)) => Some((i, cmd)),
                _ => None,
            })
    }

    pub fn find_command(&self, name: Option<&str>) -> Option<&'static CommandDescription> {
        self.find_command_index(name).map(|(_, cmd)| cmd)
    }

    pub fn dispatch_verb(&self, args: &[String], context: &mut C) -> Result<i32> {
        let name = args.first().map(String::as_str);
        let Some(verb) = self.find_verb(name) else {
            let verbs: Vec<&str> = self.verbs().map(|v| v.verb).collect();
            return Err(match name {
                Some(name) => match strv_find_closest(&verbs, name) {
                    Some(found) => log_error_synthetic!(
                        Errno::EINVAL,
                        "Unknown command verb '{name}', did you mean '{found}'?"
                    ),
                    None => log_error_synthetic!(Errno::EINVAL, "Unknown command verb '{name}'."),
                },
                None if verbs.len() >= 2 => {
                    log_error_synthetic!(
                        Errno::EINVAL,
                        "Command verb required (one of {}).",
                        verbs.join(", ")
                    )
                }
                None => {
                    log_error_synthetic!(Errno::EINVAL, "Command verb '{}' required.", verbs[0])
                }
            });
        };

        let left = args.len().max(1);
        if verb.min_args != VERB_ANY && left < verb.min_args as usize {
            return Err(log_error_synthetic!(Errno::EINVAL, "Too few arguments."));
        }
        if verb.max_args != VERB_ANY && left > verb.max_args as usize {
            return Err(log_error_synthetic!(Errno::EINVAL, "Too many arguments."));
        }
        if verb.flags.contains(VerbFlags::ONLINE_ONLY) && running_in_chroot_or_offline() {
            log_info!("Running in chroot, ignoring command '{}'", verb.verb);
            return Ok(0);
        }

        match name {
            None => (verb.dispatch)(&[verb.verb.to_string()], verb.data, context),
            Some(_) => (verb.dispatch)(args, verb.data, context),
        }
    }

    /// The verbs and group markers that belong to the command at `index`.
    fn command_items(&self, index: usize, cmd: &CommandDescription) -> &'static [Item<C>] {
        let shared = |i: &Item<C>| matches!(i, Item::Command(c) if c.flags.contains(CommandFlags::VERBS_SHARED));
        let mut rest = &self.items[index + 1..];
        if cmd.flags.contains(CommandFlags::VERBS_SHARED) {
            while rest.first().is_some_and(shared) {
                rest = &rest[1..];
            }
        }
        let end = rest
            .iter()
            .position(|i| matches!(i, Item::Command(_)))
            .unwrap_or(rest.len());
        &rest[..end]
    }

    fn print_verb_option_help(&self, cmd: &CommandDescription, items: &[Item<C>]) -> Result {
        let mut tables: Vec<(&str, Table)> = Vec::new();
        for item in items {
            match item {
                Item::Group(name) => tables.push((name, Table::new(&["verb", "help"]))),
                Item::Verb(v) => {
                    if tables.is_empty() {
                        tables.push(("Commands", Table::new(&["verb", "help"])));
                    }
                    if !v.flags.contains(VerbFlags::DEPRECATED)
                        && !v.help.is_empty()
                        && let Some((_, table)) = tables.last_mut()
                    {
                        verb_add_help_one(table, v);
                    }
                }
                Item::Command(_) => {}
            }
        }
        let n_verbs = tables.len();

        let Some(mut options) = options_find_namespace(self.options, cmd.option_namespace) else {
            return Err(log_error_synthetic!(
                Errno::EUCLEAN,
                "Option namespace {} not found.",
                cmd.option_namespace.unwrap_or("(unnamed)")
            ));
        };
        while !options.is_empty() {
            let (table, group, n) = options_get_help_table_group(options, cmd.option_groups);
            if let Some(table) = table {
                tables.push((group.unwrap_or("Options"), table));
            }
            options = &options[n..];
        }

        for (_, table) in &mut tables {
            table.set_header(false);
        }
        if cmd.flags.contains(CommandFlags::HELP_SEPARATE) {
            let (verbs, options) = tables.split_at_mut(n_verbs);
            let _ = table_sync_all_column_widths(0, verbs.iter_mut().map(|t| &mut t.1).collect());
            let _ = table_sync_all_column_widths(0, options.iter_mut().map(|t| &mut t.1).collect());
        } else {
            let _ = table_sync_all_column_widths(0, tables.iter_mut().map(|t| &mut t.1).collect());
        }

        for (group, table) in &mut tables {
            if table.is_empty() {
                continue;
            }
            help_section(group);
            table.print_or_warn()?;
        }
        Ok(())
    }

    /// Prints `--help`, through a pager if the program has a switch for that.
    pub fn command_print_help(&self, pager: Option<PagerFlags>) -> Result<i32> {
        self.command_print_help_full(None, "", pager)
    }

    pub fn command_print_help_name(&self, name: &str, pager: Option<PagerFlags>) -> Result<i32> {
        self.command_print_help_full(Some(name), "", pager)
    }

    /// # Panics
    /// If the program has no command of that name.
    #[expect(clippy::expect_used, reason = "C asserts that as well")]
    pub fn command_print_help_full(
        &self,
        name: Option<&str>,
        footer_ansi_seq: &str,
        pager: Option<PagerFlags>,
    ) -> Result<i32> {
        let (index, cmd) = self
            .find_command_index(name)
            .expect("the command is declared");
        let items = self.command_items(index, cmd);

        if let Some(flags) = pager {
            pager_open(flags);
        }

        if cmd.argspec.is_empty() {
            let have_verbs = items.iter().any(|i| match i {
                Item::Verb(v) => !v.help.is_empty(),
                _ => false,
            });
            help_cmdline(if have_verbs {
                "[OPTION…] COMMAND …"
            } else {
                "[OPTION…]"
            });
        }
        for spec in cmd.argspec {
            help_cmdline(&format!("[OPTION…] {spec}"));
        }

        print_wrapped(
            cmd.abstract_,
            &format!("{}{}", ansi_highlight(), ansi_add_italics()),
        )?;
        self.print_verb_option_help(cmd, items)
            .map_err(|e| log_error_errno!(e, "Failed to print verb&option help"))?;
        print_wrapped(cmd.footer, footer_ansi_seq)?;
        print_man_links(cmd.man_pages);
        Ok(0)
    }

    /// Prints the help of a single verb, with its own options.
    ///
    /// # Panics
    /// If the program has no verb of that name, or it does not belong to a command.
    #[expect(clippy::expect_used, reason = "C asserts both as well")]
    pub fn command_print_verb_help(&self, name: &str, pager: Option<PagerFlags>) -> Result<i32> {
        let (index, verb) = self
            .items
            .iter()
            .enumerate()
            .find_map(|(i, item)| match item {
                Item::Verb(v) if v.verb == name => Some((i, v)),
                _ => None,
            })
            .expect("the verb is declared");
        let cmd = self.items[..index]
            .iter()
            .rev()
            .find_map(|i| {
                if let Item::Command(c) = i {
                    Some(c)
                } else {
                    None
                }
            })
            .expect("a command comes before its verbs");

        if let Some(flags) = pager {
            pager_open(flags);
        }

        let options = if verb.flags.contains(VerbFlags::OPTION_REQUIRED) {
            " OPTION…"
        } else if verb.option_namespace.is_some() {
            " [OPTION…]"
        } else {
            ""
        };
        if verb.argspec.is_empty() {
            help_cmdline(&format!("[OPTION…] {}{options}", verb.verb));
        }
        for spec in verb.argspec {
            help_cmdline(&format!("[OPTION…] {}{options} {spec}", verb.verb));
        }

        if !verb.help.is_empty() {
            print_wrapped(
                &format!("{}.", verb.help),
                &format!("{}{}", ansi_highlight(), ansi_add_italics()),
            )?;
        }

        if let Some(namespace) = verb.option_namespace {
            let Some(options) = options_find_namespace(self.options, Some(namespace)) else {
                return Err(log_error_synthetic!(
                    Errno::EUCLEAN,
                    "Option namespace {namespace} not found."
                ));
            };
            if let (Some(table), _, _) = options_get_help_table_group(options, None) {
                help_section("Options");
                table.print_or_warn()?;
            }
        }

        let deprecated = verb.flags.contains(VerbFlags::DEPRECATED);
        print_wrapped(
            verb.footer,
            if deprecated { ansi_highlight_red() } else { "" },
        )?;
        print_man_links(cmd.man_pages);
        Ok(0)
    }

    fn verb_build_json(&self, verb: &Verb<C>) -> Result<Value> {
        let mut o = Map::new();
        o.insert("names".into(), vec![verb.verb].into());
        if !verb.help.is_empty() {
            o.insert("abstract".into(), vec![verb.help].into());
        }
        if let Some(namespace) = verb.option_namespace
            && let Some(options) = options_build_json(self.options, Some(namespace), None)?
        {
            o.insert("options".into(), options);
        }
        if !verb.footer.is_empty() {
            o.insert("postscript".into(), vec![verb.footer].into());
        }
        if verb.min_args != VERB_ANY {
            o.insert("minArguments".into(), verb.min_args.into());
        }
        if verb.max_args != VERB_ANY {
            o.insert("maxArguments".into(), verb.max_args.into());
        }
        for (flag, name) in [
            (VerbFlags::DEFAULT, "isDefault"),
            (VerbFlags::DEPRECATED, "isDeprecated"),
            (VerbFlags::ONLINE_ONLY, "isOnlineOnly"),
        ] {
            if verb.flags.contains(flag) {
                o.insert(name.into(), true.into());
            }
        }
        Ok(o.into())
    }

    fn command_build_json(&self, index: usize, cmd: &CommandDescription) -> Result<Value> {
        let mut verbs = Vec::new();
        for item in self.command_items(index, cmd) {
            if let Item::Verb(v) = item {
                verbs.push(self.verb_build_json(v)?);
            }
        }

        let mut o = Map::new();
        o.insert("names".into(), cmd.names.to_vec().into());
        o.insert("project".into(), "systemd".into());
        o.insert("version".into(), PROJECT_VERSION_FULL.into());
        o.insert(
            "features".into(),
            SYSTEMD_FEATURES.split(' ').collect::<Vec<_>>().into(),
        );
        if !cmd.abstract_.is_empty() {
            o.insert("abstract".into(), vec![cmd.abstract_].into());
        }
        if !cmd.footer.is_empty() {
            o.insert("postscript".into(), vec![cmd.footer].into());
        }
        if let Some(options) =
            options_build_json(self.options, cmd.option_namespace, cmd.option_groups)?
        {
            o.insert("options".into(), options);
        }
        if !verbs.is_empty() {
            o.insert("verbs".into(), verbs.into());
        }
        Ok(o.into())
    }

    /// Describes all commands in the format of the CLI Introspection Specification.
    pub fn introspect_cli(&self, flags: FormatFlags) -> Result<i32> {
        let flags = if flags.contains(FormatFlags::OFF) {
            FormatFlags::PRETTY_AUTO
        } else {
            flags
        };
        let mut commands = Vec::new();
        for (index, item) in self.items.iter().enumerate() {
            if let Item::Command(cmd) = item {
                commands.push(self.command_build_json(index, cmd)?);
            }
        }
        if commands.is_empty() {
            return Err(log_error_synthetic!(
                Errno::ENODATA,
                "No command description defined, cannot introspect."
            ));
        }
        let mut o = Map::new();
        o.insert(
            "mediaType".into(),
            "application/vnd.io.systemd.cli-introspection-0".into(),
        );
        o.insert("commands".into(), commands.into());
        json::dump_stdout(Some(&o.into()), flags)?;
        Ok(0)
    }
}

#[cfg(test)]
#[path = "tests/verbs.rs"]
mod tests;
