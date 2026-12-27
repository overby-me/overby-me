//! systemd-sysctl: `src/sysctl/sysctl.c`

sd_basic::link_shared_library!();

use std::ffi::OsString;
use std::io::{BufWriter, Write};
use std::process::ExitCode;

use indexmap::IndexMap;
use nix::sys::stat::{Mode, fchmod, umask};
use sd_basic::conf_files::{ConfFilesFlags, conf_file_read, conf_files_list_strv};
use sd_basic::constants::conf_paths;
use sd_basic::creds_util::get_credentials_dir;
use sd_basic::errno::{errno_is_fs_write_refused, errno_is_privilege, errno_of};
use sd_basic::fd_util::AT_FDCWD;
use sd_basic::fs_util::conservative_rename;
use sd_basic::glob_util::{glob_extend, string_is_glob};
use sd_basic::log::{LOG_DEBUG, LOG_WARNING, SyntaxLocation};
use sd_basic::mkdir::mkdir_p;
use sd_basic::path_util::{filename_is_valid, path_glob_can_match, path_join, path_startswith};
use sd_basic::string_util::{StringSafeFlags, string_is_safe};
use sd_basic::sysctl_util::{sysctl_normalize, sysctl_write, sysctl_write_verify};
use sd_basic::tmpfile_util::{TmpfileCleanup, fopen_temporary};
use sd_basic::{
    Errno, Result, log_debug, log_debug_errno, log_error_errno, log_info, log_syntax,
    log_warning_errno,
};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{
    CAT_CONFIG, HELP, INTROSPECT_CLI, NO_PAGER, Opt, TLDR, VERSION, option_group, option_long,
};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::pretty_print::{CatFlags, cat_files};
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

const WHITESPACE: &[char] = &[' ', '\t', '\n', '\r'];
const PROC_SYS: &str = "/proc/sys";
const RUN_SYSCTL_D: &str = "/run/sysctl.d/";

struct Args {
    prefixes: Vec<String>,
    cat_flags: CatFlags,
    strict: bool,
    verify: bool,
    inline: bool,
    pager_flags: PagerFlags,
    save_file: Option<String>,
    revert_file: Option<String>,
    config: Vec<String>,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-sysctl"],
    abstract_: "Apply kernel sysctl settings.",
    argspec: &["[CONFIGURATION FILE…]"],
    man_pages: &["systemd-sysctl.service(8)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    option_group("Commands"),
    HELP,
    VERSION,
    CAT_CONFIG,
    TLDR,
    option_group("Options"),
    option_long(
        "prefix",
        "PATH",
        "Only apply rules with the specified prefix",
    ),
    NO_PAGER,
    option_long("strict", "", "Fail on any kind of failures"),
    option_long("verify", "", "Verify sysctl values after write"),
    option_long("inline", "", "Treat arguments as configuration lines"),
    option_long(
        "save",
        "FILENAME",
        "Write loaded settings to the specified file",
    ),
    option_long(
        "revert",
        "FILENAME",
        "Remove the specified file from /run/sysctl.d/",
    ),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

struct SysctlOption {
    /// None for a "negative match", which only keeps globs from matching the key.
    value: Option<String>,
    ignore_failure: bool,
}

struct Context {
    args: Args,
    options: IndexMap<String, SysctlOption>,
}

/// The first error counts, but the others are tried all the same.
fn gather(ret: &mut Result, r: Result) {
    *ret = ret.and(r);
}

impl Context {
    fn test_prefix(&self, p: &str) -> bool {
        self.args.prefixes.is_empty()
            || self
                .args
                .prefixes
                .iter()
                .any(|prefix| path_startswith(p, prefix).is_some())
    }

    fn write_or_warn(
        &self,
        key: &str,
        value: &str,
        ignore_failure: bool,
        ignore_enoent: bool,
    ) -> Result {
        let r = if self.args.verify {
            sysctl_write_verify(key, value)
        } else {
            sysctl_write(key, value)
        };
        let Err(e) = r else { return Ok(()) };
        // Containers and services with reduced privileges cannot write most of them, which is no
        // reason to fail, except in strict mode.
        if ignore_failure || (!self.args.strict && errno_is_fs_write_refused(e)) {
            log_debug_errno!(e, "Couldn't write '{value}' to '{key}', ignoring");
        } else if ignore_enoent && e == Errno::ENOENT {
            log_warning_errno!(e, "Couldn't write '{value}' to '{key}', ignoring");
        } else {
            return Err(log_error_errno!(e, "Couldn't write '{value}' to '{key}'"));
        }
        Ok(())
    }

    fn apply_glob_option_with_prefix(
        &self,
        glob: &str,
        value: &str,
        ignore_failure: bool,
        prefix: Option<&str>,
    ) -> Result {
        let explicit = |key: &str| {
            let exists = self.options.contains_key(key);
            if exists {
                log_debug!("Not setting {key} (explicit setting exists).");
            }
            exists
        };

        let mut key = glob.to_owned();
        if let Some(prefix) = prefix {
            let matching = path_glob_can_match(glob, prefix).map_err(|e| {
                log_error_errno!(
                    e,
                    "Failed to check if the glob '{glob}' matches prefix '{prefix}'"
                )
            })?;
            let Some(matching) = matching else {
                log_debug!("The glob '{glob}' does not match prefix '{prefix}'.");
                return Ok(());
            };
            log_debug!("The glob '{glob}' is prefixed with '{prefix}': '{matching}'");
            key = matching;
            if !string_is_glob(&key) {
                if explicit(&key) {
                    return Ok(());
                }
                return self.write_or_warn(&key, value, ignore_failure, true);
            }
        }

        let mut paths = Vec::new();
        if let Err(e) = glob_extend(
            &mut paths,
            &path_join(&[PROC_SYS, &key]),
            libc::GLOB_NOCHECK,
        ) {
            if e == Errno::ENOENT {
                log_debug!("No match for glob: {glob}");
            } else if ignore_failure || errno_is_privilege(e) {
                log_debug_errno!(e, "Failed to resolve glob '{glob}', ignoring");
            } else {
                return Err(log_error_errno!(e, "Couldn't resolve glob '{glob}'"));
            }
            return Ok(());
        }

        let mut r = Ok(());
        for s in &paths {
            let Some(key) = path_startswith(s, PROC_SYS) else {
                continue;
            };
            if !explicit(key) {
                gather(
                    &mut r,
                    self.write_or_warn(key, value, ignore_failure, !self.args.strict),
                );
            }
        }
        r
    }

    fn apply_glob_option(&self, glob: &str, value: &str, ignore_failure: bool) -> Result {
        if self.args.prefixes.is_empty() {
            return self.apply_glob_option_with_prefix(glob, value, ignore_failure, None);
        }
        let mut r = Ok(());
        for prefix in &self.args.prefixes {
            gather(
                &mut r,
                self.apply_glob_option_with_prefix(glob, value, ignore_failure, Some(prefix)),
            );
        }
        r
    }

    fn apply_all(&self) -> Result {
        let mut r = Ok(());
        for (key, option) in &self.options {
            let Some(value) = &option.value else { continue };
            gather(
                &mut r,
                if string_is_glob(key) {
                    self.apply_glob_option(key, value, option.ignore_failure)
                } else {
                    self.write_or_warn(key, value, option.ignore_failure, !self.args.strict)
                },
            );
        }
        r
    }

    fn filter_options(&mut self) {
        let mut options = std::mem::take(&mut self.options);
        options.retain(|key, _| string_is_glob(key) || self.test_prefix(key));
        self.options = options;
    }

    fn parse_line(&mut self, fname: &str, line: u32, buffer: &str) -> Result {
        let at = || SyntaxLocation {
            config_file: Some(fname),
            config_line: line,
            ..Default::default()
        };
        let (ignore_failure, rest) = match buffer.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, buffer),
        };
        let (key, value) = match rest.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None if ignore_failure => (rest, None),
            None => {
                log_syntax!(
                    at(),
                    LOG_WARNING,
                    "Line is not an assignment, ignoring: {buffer}"
                );
                return Err(Errno::EINVAL);
            }
        };
        let key = sysctl_normalize(key.trim_matches(WHITESPACE));
        let value = value.map(|v| v.trim_matches(WHITESPACE));

        if self.args.save_file.is_some() {
            // Anything else might not come back the same way from the file.
            let safe = StringSafeFlags::ALLOW_BACKSLASHES
                | StringSafeFlags::ALLOW_QUOTES
                | StringSafeFlags::ALLOW_GLOBS;
            if !string_is_safe(&key, safe)
                || value.is_some_and(|v| !string_is_safe(v, safe | StringSafeFlags::ALLOW_EMPTY))
            {
                log_syntax!(
                    at(),
                    LOG_WARNING,
                    "Ignoring unsafe key and/or value for '{key}'."
                );
                return Err(Errno::EINVAL);
            }
        } else if !string_is_glob(&key) && !self.test_prefix(&key) {
            // What is saved is filtered only after that.
            return Ok(());
        }

        if let Some(existing) = self.options.get_mut(&key) {
            if value == existing.value.as_deref() {
                existing.ignore_failure |= ignore_failure;
                return Ok(());
            }
            log_syntax!(
                at(),
                LOG_DEBUG,
                "Overwriting earlier assignment of '{key}'."
            );
            self.options.shift_remove(&key);
        }
        // C forgets the flag of a negative match, which has nothing to fail.
        let ignore_failure = ignore_failure && value.is_some();
        self.options.insert(
            key,
            SysctlOption {
                value: value.map(Into::into),
                ignore_failure,
            },
        );
        Ok(())
    }

    fn parse_file(&mut self, path: &str, ignore_enoent: bool) -> Result {
        let mut parse = |fname: &str, line: u32, buffer: &str, _: Option<&mut bool>| {
            self.parse_line(fname, line, buffer)
        };
        conf_file_read(
            None,
            &conf_paths("sysctl.d"),
            path,
            &mut parse,
            ignore_enoent,
            None,
        )
        .map(drop)
    }

    fn read_credential_lines(&mut self) -> Result {
        let d = match get_credentials_dir() {
            Ok(d) => d,
            Err(Errno::ENXIO) => return Ok(()),
            Err(e) => return Err(log_error_errno!(e, "Failed to get credentials directory")),
        };
        self.parse_file(&path_join(&[&d, "sysctl.extra"]), true)
    }

    fn save_options(&self, filename: &str) -> Result {
        if self.options.is_empty() {
            log_info!("No sysctl settings loaded, not creating '{filename}'.");
            return Ok(());
        }
        mkdir_p(RUN_SYSCTL_D, 0o755)
            .map_err(|e| log_error_errno!(e, "Failed to create directory '{RUN_SYSCTL_D}'"))?;

        let path = path_join(&[RUN_SYSCTL_D, filename]);
        let (f, temp_path) = fopen_temporary(&path)
            .map_err(|e| log_error_errno!(e, "Failed to open a temporary file for '{path}'"))?;
        let mut cleanup = TmpfileCleanup::new(AT_FDCWD, Some(temp_path.clone()));
        fchmod(&f, Mode::from_bits_truncate(0o644))
            .map_err(|e| log_error_errno!(e, "Failed to chmod '{temp_path}'"))?;

        let mut f = BufWriter::new(f);
        let mut write = || {
            writeln!(f, "# This is generated by systemd-sysctl.")?;
            for (key, option) in &self.options {
                let dash = if option.ignore_failure || option.value.is_none() {
                    "-"
                } else {
                    ""
                };
                match &option.value {
                    Some(value) => writeln!(f, "{dash}{key} = {value}")?,
                    None => writeln!(f, "{dash}{key}")?,
                }
            }
            f.flush()
        };
        write().map_err(|e| log_error_errno!(errno_of(&e), "Failed to flush '{temp_path}'"))?;

        conservative_rename(&temp_path, &path)
            .map_err(|e| log_error_errno!(e, "Failed to rename '{temp_path}' to '{path}'"))?;
        cleanup.disarm();
        Ok(())
    }
}

fn parse_conf_filename(src: &str, option: &str) -> Result<Option<String>> {
    let invalid = |message: String| Err(log_error_synthetic!(Errno::EINVAL, "{message}"));
    if src.is_empty() {
        return invalid(format!("Cannot use an empty filename for {option}."));
    }
    if src.starts_with('.') {
        return invalid(format!(
            "Dot-prefixed filenames are not allowed for {option}."
        ));
    }
    let name = if src.ends_with(".conf") {
        src.to_owned()
    } else {
        format!("{src}.conf")
    };
    if !filename_is_valid(&name) {
        return invalid(format!(
            "Invalid file name '{name}' specified for {option}."
        ));
    }
    Ok(Some(name))
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        prefixes: Vec::new(),
        cat_flags: CatFlags::CONFIG_OFF,
        strict: false,
        verify: false,
        inline: false,
        pager_flags: PagerFlags::empty(),
        save_file: None,
        revert_file: None,
        config: Vec::new(),
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "cat-config" => args.cat_flags = CatFlags::CONFIG_ON,
            "tldr" => args.cat_flags = CatFlags::TLDR,
            "prefix" => {
                // Once these had to be paths in /proc/sys, now they are names of settings.
                let normalized = sysctl_normalize(opts.arg());
                let prefix = path_startswith(&normalized, PROC_SYS).map(str::to_owned);
                args.prefixes.push(prefix.unwrap_or(normalized));
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "strict" => args.strict = true,
            "verify" => args.verify = true,
            "inline" => args.inline = true,
            "save" => args.save_file = parse_conf_filename(opts.arg(), "--save=")?,
            "revert" => args.revert_file = parse_conf_filename(opts.arg(), "--revert=")?,
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    args.config = opts.args();

    let invalid = |message: &str| Err(log_error_synthetic!(Errno::EINVAL, "{message}"));
    if args.cat_flags != CatFlags::CONFIG_OFF && !args.config.is_empty() {
        return invalid("Positional arguments are not allowed with --cat-config/--tldr.");
    }
    if args.inline && args.config.is_empty() {
        return invalid("--inline requires positional arguments.");
    }
    if args.save_file.is_some() && args.config.is_empty() {
        return invalid("--save= requires positional arguments.");
    }
    Ok(Some(args))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };
    umask(Mode::from_bits_truncate(0o022));

    if let Some(file) = &args.revert_file {
        let path = path_join(&[RUN_SYSCTL_D, file]);
        match nix::unistd::unlink(path.as_str()) {
            Ok(()) | Err(Errno::ENOENT) => {}
            Err(e) => return Err(log_error_errno!(e, "Failed to remove '{path}'")),
        }
    }

    let mut c = Context {
        args,
        options: IndexMap::new(),
    };
    let mut r = Ok(());
    if c.args.config.is_empty() {
        let files = conf_files_list_strv(
            Some(".conf"),
            None,
            ConfFilesFlags::WARN,
            &conf_paths("sysctl.d"),
        )
        .map_err(|e| log_error_errno!(e, "Failed to enumerate sysctl.d files"))?;
        if c.args.cat_flags != CatFlags::CONFIG_OFF {
            pager_open(c.args.pager_flags);
            return cat_files(None, &files, c.args.cat_flags).map(|()| 0);
        }
        for f in &files {
            gather(&mut r, c.parse_file(f, true));
        }
        gather(&mut r, c.read_credential_lines());
    } else {
        for (pos, arg) in (1..).zip(c.args.config.clone()) {
            if !c.args.inline {
                gather(&mut r, c.parse_file(&arg, false));
                continue;
            }
            let s = arg.trim_start_matches(WHITESPACE);
            if !s.is_empty() && !s.starts_with('#') {
                gather(&mut r, c.parse_line("(argument)", pos, s));
            }
        }
        if let Some(file) = c.args.save_file.clone() {
            // Like upstream this forgets errors from reading the files.
            r = Ok(());
            c.save_options(&file)?;
            c.filter_options();
        }
    }
    gather(&mut r, c.apply_all());
    r.map(|()| 0)
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(argv: &[&str]) -> Context {
        let argv = [&["systemd-sysctl"], argv].concat();
        let args = parse_argv(argv.iter().map(Into::into).collect())
            .unwrap()
            .unwrap();
        Context {
            args,
            options: IndexMap::new(),
        }
    }

    fn options(c: &Context) -> Vec<(&str, Option<&str>, bool)> {
        c.options
            .iter()
            .map(|(k, o)| (k.as_str(), o.value.as_deref(), o.ignore_failure))
            .collect()
    }

    #[test]
    fn keys_and_values() {
        let mut c = context(&[]);
        for l in [
            "net.ipv4.ip_forward = 1",
            "net/ipv4/conf/eth0.5/forwarding=0",
            "-kernel.printk =  4 4 1 7 ",
            "kernel.empty=",
            "a.b=c=d",
            "-net.ipv4.conf.lo.*",
        ] {
            assert_eq!(c.parse_line("test", 1, l), Ok(()), "{l}");
        }
        assert_eq!(
            options(&c),
            [
                ("net/ipv4/ip_forward", Some("1"), false),
                ("net/ipv4/conf/eth0.5/forwarding", Some("0"), false),
                ("kernel/printk", Some("4 4 1 7"), true),
                ("kernel/empty", Some(""), false),
                ("a/b", Some("c=d"), false),
                ("net/ipv4/conf/lo/*", None, false),
            ]
        );
        assert_eq!(c.parse_line("test", 1, "no.value"), Err(Errno::EINVAL));
    }

    #[test]
    fn the_last_assignment_counts_and_moves_to_the_end() {
        let mut c = context(&[]);
        for l in ["a=1", "b=2", "-a=1", "a=3", "b=2"] {
            c.parse_line("test", 1, l).unwrap();
        }
        assert_eq!(
            options(&c),
            [("b", Some("2"), false), ("a", Some("3"), false)]
        );
    }

    #[test]
    fn prefixes_leave_out_the_others_but_no_globs() {
        let mut c = context(&["--prefix=net.ipv4"]);
        for l in ["net.ipv4.x=1", "net.ipv6.x=1", "vm.*=1"] {
            c.parse_line("test", 1, l).unwrap();
        }
        assert_eq!(
            options(&c),
            [("net/ipv4/x", Some("1"), false), ("vm/*", Some("1"), false)]
        );
    }
}
