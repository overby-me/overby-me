//! systemd-delta: `src/delta/delta.c`

#[macro_use(println)]
extern crate sd_basic;

sd_basic::link_shared_library!();

use sd_basic::stdio::stdout;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write;
use std::process::ExitCode;

use indexmap::IndexMap;
use nix::dir::Dir;
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;
use sd_basic::ansi_color::{ansi_highlight, ansi_highlight_green, ansi_highlight_red, ansi_normal};
use sd_basic::chase::{ChaseFlags, chase};
use sd_basic::dirent_util::read_entries_all;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::fs_util::{get_files_in_directory, readlink_malloc};
use sd_basic::glyph_util::{Glyph, glyph};
use sd_basic::log::log_open;
use sd_basic::path_util::{path_equal, path_is_absolute, path_join, path_simplify};
use sd_basic::process_util::{
    ForkFlags, ForkResult, WaitFlags, pidref_safe_fork, pidref_wait_for_terminate_and_check,
};
use sd_basic::stat_util::null_or_empty_path;
use sd_basic::{Errno, Result, log_debug, log_error_errno};
use sd_shared::log_error_synthetic;
use sd_shared::main_func::{log_setup, main_function};
use sd_shared::options::{HELP, INTROSPECT_CLI, NO_PAGER, Opt, VERSION, option, option_long};
use sd_shared::pager::{PagerFlags, pager_open};
use sd_shared::parse_argument::parse_boolean_argument;
use sd_shared::verbs::{Cli, CommandDescription, Item, command};
use sd_varlink::json::FormatFlags;

const PREFIXES: &[&str] = &[
    "/etc",
    "/run",
    "/usr/local/lib",
    "/usr/local/share",
    "/usr/lib",
    "/usr/share",
];

const SUFFIXES: &[&str] = &[
    "sysctl.d",
    "tmpfiles.d",
    "modules-load.d",
    "binfmt.d",
    "systemd/system",
    "systemd/user",
    "systemd/system-preset",
    "systemd/user-preset",
    "udev/rules.d",
    "modprobe.d",
];

const HAVE_DROPINS: &[&str] = &["systemd/system", "systemd/user"];

bitflags::bitflags! {
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct Show: u32 {
        const MASKED = 1 << 0;
        const EQUIVALENT = 1 << 1;
        const REDIRECTED = 1 << 2;
        const OVERRIDDEN = 1 << 3;
        const UNCHANGED = 1 << 4;
        const EXTENDED = 1 << 5;
        const DEFAULTS = Self::MASKED.bits() | Self::EQUIVALENT.bits() | Self::REDIRECTED.bits()
            | Self::OVERRIDDEN.bits() | Self::EXTENDED.bits();
    }
}

struct Args {
    pager_flags: PagerFlags,
    diff: Option<bool>,
    flags: Show,
    suffixes: Vec<String>,
}

const ITEMS: &[Item<()>] = &[command(CommandDescription {
    names: &["systemd-delta"],
    abstract_: "Find overridden configuration files.",
    argspec: &["[SUFFIX…]"],
    man_pages: &["systemd-delta(1)"],
    ..CommandDescription::EMPTY
})];

const OPTIONS: &[Opt] = &[
    HELP,
    VERSION,
    NO_PAGER,
    option(
        "t",
        "type",
        "TYPE...",
        "Only display a selected set of override types",
    ),
    option_long("diff", "yes|no", "Show a diff when overridden files differ").optional_arg(),
    INTROSPECT_CLI,
];

static CLI: Cli<()> = Cli {
    items: ITEMS,
    options: OPTIONS,
};

fn equivalent(a: &str, b: &str) -> Result<bool> {
    let resolve = |p| chase(p, None, ChaseFlags::TRAIL_SLASH).map(|c| c.path);
    Ok(path_equal(&resolve(a)?, &resolve(b)?))
}

/// Paths by name, in the order they were found.
type Paths = IndexMap<String, String>;

/// The file with the highest and with the lowest priority of each name, and the drop-ins by the name
/// of the unit.
#[derive(Default)]
struct Found {
    top: Paths,
    bottom: Paths,
    drops: HashMap<String, Paths>,
}

impl Found {
    fn add(&mut self, dir: &str, name: &str) -> String {
        let p = path_join(&[dir, name]);
        log_debug!("Adding at top: {name} {} {p}", glyph(Glyph::ArrowRight));
        self.top.entry(name.into()).or_insert_with(|| p.clone());

        log_debug!("Adding at bottom: {name} {} {p}", glyph(Glyph::ArrowRight));
        self.bottom.insert(name.into(), p.clone());
        p
    }

    fn enumerate_dir_d(&mut self, toppath: &str, drop: &str) -> Result {
        let path = path_join(&[toppath, drop]);
        log_debug!("Looking at {path}");
        let unit = drop.rsplit_once('.').ok_or(Errno::EINVAL)?.0;

        let mut list = get_files_in_directory(&path)
            .map_err(|e| log_error_errno!(e, "Failed to enumerate {path}"))?;
        list.sort();
        for file in list.iter().filter(|f| f.ends_with(".conf")) {
            let p = self.add(&path, file);
            log_debug!(
                "Adding to drops: {unit} {0} {file} {0} {p}",
                glyph(Glyph::ArrowRight)
            );
            self.drops
                .entry(unit.into())
                .or_default()
                .entry(file.clone())
                .or_insert(p);
        }
        Ok(())
    }

    fn enumerate_dir(&mut self, path: &str, dropins: bool) -> Result {
        log_debug!("Looking at {path}");
        let mut d = match Dir::open(path, OFlag::O_DIRECTORY | OFlag::O_CLOEXEC, Mode::empty()) {
            Ok(d) => d,
            Err(Errno::ENOENT) => return Ok(()),
            Err(e) => return Err(log_error_errno!(e, "Failed to open {path}")),
        };
        let (mut dirs, mut files) = (Vec::new(), Vec::new());
        for de in read_entries_all(&mut d)? {
            let Some(name) = de.name() else { continue };
            if dropins && de.kind == libc::DT_DIR && name.ends_with(".d") {
                dirs.push(name.to_owned());
            }
            if de.is_file() {
                files.push(name.to_owned());
            }
        }
        dirs.sort();
        files.sort();

        for t in &dirs {
            self.enumerate_dir_d(path, t)?;
        }
        for t in &files {
            self.add(path, t);
        }
        Ok(())
    }
}

struct Delta {
    flags: Show,
    diff: bool,
}

impl Delta {
    fn notify_override(&self, kind: Show, top: &str, bottom: &str) -> bool {
        if !self.flags.contains(kind) {
            return false;
        }
        // The spaces align the paths with those of the most frequent kinds.
        let (color, label, space) = match kind {
            Show::MASKED => (ansi_highlight_red(), "[MASKED]", "     "),
            Show::EQUIVALENT => (ansi_highlight_green(), "[EQUIVALENT]", " "),
            Show::REDIRECTED => (ansi_highlight(), "[REDIRECTED]", " "),
            Show::EXTENDED => (ansi_highlight(), "[EXTENDED]", "   "),
            _ => (ansi_highlight(), "[OVERRIDDEN]", " "),
        };
        println!(
            "{color}{label}{}{space}{top} {} {bottom}",
            ansi_normal(),
            glyph(Glyph::ArrowRight)
        );
        true
    }

    /// Returns whether it is counted.
    fn found_override(&self, top: &str, bottom: &str) -> Result<bool> {
        if null_or_empty_path(top) == Ok(true) {
            return Ok(self.notify_override(Show::MASKED, top, bottom));
        }
        if let Ok(dest) = readlink_malloc(top) {
            let kind = if equivalent(&dest, bottom) == Ok(true) {
                Show::EQUIVALENT
            } else {
                Show::REDIRECTED
            };
            return Ok(self.notify_override(kind, top, bottom));
        }

        let shown = self.notify_override(Show::OVERRIDDEN, top, bottom);
        if !self.diff {
            return Ok(shown);
        }
        println!();
        let _ = stdout().flush();

        let flags = ForkFlags::RESET_SIGNALS
            | ForkFlags::DEATHSIG_SIGTERM
            | ForkFlags::CLOSE_ALL_FDS
            | ForkFlags::RLIMIT_NOFILE_SAFE
            | ForkFlags::LOG;
        match pidref_safe_fork("(diff)", flags)? {
            ForkResult::Parent(child) => {
                let _ = pidref_wait_for_terminate_and_check(
                    Some("diff"),
                    &child,
                    WaitFlags::LOG_ABNORMAL,
                );
                println!();
                Ok(true)
            }
            ForkResult::Child(_) => {
                use std::os::unix::process::CommandExt;

                let e = std::process::Command::new("diff")
                    .args(["-us", "--", bottom, top])
                    .exec();
                let _ = log_open();
                log_error_errno!(sd_basic::errno::errno_of(&e), "Failed to execute diff");
                // SAFETY: ends the process at once, since the exit handlers are the parent's.
                unsafe { libc::_exit(libc::EXIT_FAILURE) }
            }
        }
    }

    /// Returns the number of overrides.
    fn process_suffix(&self, suffix: &str, onlyprefix: Option<&str>) -> Result<usize> {
        let dropins = HAVE_DROPINS.contains(&suffix);
        let mut ret = Ok(());
        let mut found = Found::default();
        for p in PREFIXES {
            ret = ret.and(found.enumerate_dir(&path_join(&[p, suffix]), dropins));
        }

        let selected = |p: &str| onlyprefix.is_none_or(|prefix| p.starts_with(prefix));
        let mut n_found = 0;
        for (key, f) in &found.top {
            let o = &found.bottom[key];
            if selected(o) {
                if path_equal(o, f) {
                    if self.flags.contains(Show::UNCHANGED) {
                        println!("[UNCHANGED]  {f}");
                    }
                } else {
                    match self.found_override(f, o) {
                        Ok(counted) => n_found += usize::from(counted),
                        Err(e) => ret = ret.and(Err(e)),
                    }
                }
            }
            for o in found
                .drops
                .get(key)
                .into_iter()
                .flat_map(Paths::values)
                .filter(|o| selected(o))
            {
                n_found += usize::from(self.notify_override(Show::EXTENDED, f, o));
            }
        }
        ret.map(|()| n_found)
    }

    fn process_suffixes(&self, onlyprefix: Option<&str>) -> Result<usize> {
        SUFFIXES
            .iter()
            .map(|n| self.process_suffix(n, onlyprefix))
            .sum()
    }

    fn process_suffix_chop(&self, arg: &str) -> Result<usize> {
        if !path_is_absolute(arg) {
            return self.process_suffix(arg, None);
        }
        for p in PREFIXES {
            if let Some(suffix) = arg.strip_prefix(p) {
                return match suffix.trim_start_matches('/') {
                    "" => self.process_suffixes(Some(arg)),
                    suffix => self.process_suffix(suffix, Some(p)),
                };
            }
        }
        Err(log_error_synthetic!(
            Errno::EINVAL,
            "Invalid suffix specification {arg}."
        ))
    }
}

fn parse_flags(flag_str: &str, mut flags: Show) -> Result<Show> {
    let mut p = Some(flag_str);
    while let Some(word) =
        extract_first_word(&mut p, Some(","), ExtractFlags::DONT_COALESCE_SEPARATORS)?
    {
        flags |= match word.as_str() {
            "masked" => Show::MASKED,
            "equivalent" => Show::EQUIVALENT,
            "redirected" => Show::REDIRECTED,
            "overridden" => Show::OVERRIDDEN,
            "unchanged" => Show::UNCHANGED,
            "extended" => Show::EXTENDED,
            "default" => Show::DEFAULTS,
            _ => return Err(Errno::EINVAL),
        };
    }
    Ok(flags)
}

/// None if there is nothing left to do.
fn parse_argv(argv: Vec<OsString>) -> Result<Option<Args>> {
    let mut args = Args {
        pager_flags: PagerFlags::empty(),
        diff: None,
        flags: Show::empty(),
        suffixes: Vec::new(),
    };
    let mut opts = CLI.option_parser(argv);
    while let Some(c) = opts.option_parse()? {
        match c {
            "help" => return CLI.command_print_help(Some(args.pager_flags)).map(|_| None),
            "version" => {
                sd_shared::build::version();
                return Ok(None);
            }
            "no-pager" => args.pager_flags |= PagerFlags::DISABLE,
            "type" => {
                args.flags = parse_flags(opts.arg(), args.flags).map_err(|_e| {
                    log_error_synthetic!(Errno::EINVAL, "Failed to parse flags field.")
                })?;
            }
            "diff" => args.diff = Some(parse_boolean_argument("--diff", opts.optional_arg())?),
            "introspect-cli" => return CLI.introspect_cli(FormatFlags::OFF).map(|_| None),
            #[expect(
                clippy::unreachable,
                reason = "the parser returns only options of the table"
            )]
            _ => unreachable!(),
        }
    }
    args.suffixes = opts.args().iter().map(|s| path_simplify(s)).collect();
    Ok(Some(args))
}

fn run(argv: Vec<OsString>) -> Result<i32> {
    log_setup();
    let Some(args) = parse_argv(argv)? else {
        return Ok(0);
    };

    let mut flags = args.flags;
    if flags.is_empty() {
        flags = Show::DEFAULTS;
    }
    if args.diff == Some(true) {
        flags |= Show::OVERRIDDEN;
    }
    let delta = Delta {
        flags,
        diff: args.diff.unwrap_or(flags.contains(Show::OVERRIDDEN)),
    };

    pager_open(args.pager_flags);

    let mut r = Ok(0);
    let mut n_found = 0;
    let mut count = |k: Result<usize>| match k {
        Ok(k) => n_found += k,
        Err(e) => r = Err(e),
    };
    if args.suffixes.is_empty() {
        count(delta.process_suffixes(None));
    }
    for i in &args.suffixes {
        count(delta.process_suffix_chop(i));
    }
    if r.is_ok() {
        let separator = if n_found > 0 { "\n" } else { "" };
        println!("{separator}{n_found} overridden configuration files found.");
    }
    r
}

fn main() -> ExitCode {
    main_function(run)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_add_up() {
        let masked = parse_flags("masked", Show::empty()).unwrap();
        assert!(masked == Show::MASKED);
        assert!(parse_flags("extended", masked).unwrap() == Show::MASKED | Show::EXTENDED);
        let default = parse_flags("default,unchanged", Show::empty()).unwrap();
        assert!(default == Show::all());
        for s in ["nonsense", "masked,", "masked,,extended"] {
            assert!(parse_flags(s, Show::empty()).is_err(), "{s}");
        }
    }

    #[test]
    fn symlinks_are_equivalent_but_not_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
        std::fs::write(path("a"), "x").unwrap();
        std::fs::write(path("copy"), "x").unwrap();
        std::fs::hard_link(path("a"), path("hard")).unwrap();
        std::os::unix::fs::symlink("a", path("soft")).unwrap();
        assert_eq!(equivalent(&path("a"), &path("soft")), Ok(true));
        assert_eq!(equivalent(&path("a"), &path("hard")), Ok(false));
        assert_eq!(equivalent(&path("a"), &path("copy")), Ok(false));
    }
}
