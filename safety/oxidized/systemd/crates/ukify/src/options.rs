//! The command line, by the rules of Python's argparse: options may be anywhere, but all words that are none have to be next to each other.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

use sd_basic::build::{GIT_VERSION, PROJECT_VERSION};

use crate::error::{Error, Result};
use crate::items::{Action, ITEMS, Item};
use crate::python::repr_os;
use crate::section::Section;
use crate::tools::Tools;

/// A value that nobody has looked into. It may not be UTF-8.
pub type Text = OsString;

/// A setting that is a text, or `@` and the path of a file with it. For upstream some of them also change from a text to a path, which
/// shows in the summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Text(Text),
    Path(PathBuf),
}

impl Source {
    pub fn text(s: &OsStr) -> Self {
        Self::Text(s.into())
    }

    pub fn path(s: &OsStr) -> Self {
        Self::Path(crate::python::path(s))
    }

    pub fn as_os_str(&self) -> &OsStr {
        match self {
            Self::Text(s) => s,
            Self::Path(p) => p.as_os_str(),
        }
    }

    /// Whether Python takes it for true: only an empty text is not.
    pub fn is_set(&self) -> bool {
        !matches!(self, Self::Text(s) if s.is_empty())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Verb {
    #[default]
    Build,
    Genkey,
    Inspect,
}

/// All settings: first as given, and after [`Namespace::finalize()`](Self::finalize) as they are used.
#[derive(Debug)]
pub struct Namespace {
    pub positional: Vec<OsString>,
    pub summary: bool,
    pub config: Option<PathBuf>,
    pub linux: Option<PathBuf>,
    pub os_release: Option<Source>,
    pub cmdline: Option<Source>,
    pub initrd: Option<Vec<PathBuf>>,
    pub efifw: Vec<PathBuf>,
    pub microcode: Option<PathBuf>,
    pub splash: Option<PathBuf>,
    pub devicetree: Option<PathBuf>,
    pub devicetree_auto: Vec<PathBuf>,
    pub hwids: Option<Text>,
    pub uname: Option<Text>,
    pub sbat: Vec<Text>,
    pub pcrpkey: Option<PathBuf>,
    /// `--section=`, which becomes `sections`
    pub section_arguments: Vec<OsString>,
    pub sections: Vec<Section>,
    pub profile: Option<Source>,
    pub join_profiles: Vec<OsString>,
    pub sign_profiles: Vec<Text>,
    pub pcrsig: Option<Source>,
    pub join_pcrsig: Option<OsString>,
    pub efi_arch: Option<Text>,
    pub stub: Option<Source>,
    pub pcr_banks: Option<Vec<String>>,
    pub signing_engine: Option<Text>,
    pub signing_provider: Option<Text>,
    pub certificate_provider: Option<Text>,
    pub signtool: Option<Text>,
    /// A path, or something that an engine or a provider knows
    pub sb_key: Option<Source>,
    pub sb_cert: Option<Source>,
    pub sb_cert_common_name: Option<Text>,
    pub sb_certdir: OsString,
    pub sb_cert_name: Option<Text>,
    /// In days
    pub sb_cert_validity: i64,
    pub sign_kernel: Option<bool>,
    pub sign_initrd_pcrs: Option<bool>,
    /// The elements of these lists with the same index belong together. A configuration file can leave gaps.
    pub pcr_private_keys: Option<Vec<Option<OsString>>>,
    pub pcr_public_keys: Option<Vec<Option<OsString>>>,
    pub pcr_certificates: Option<Vec<Option<OsString>>>,
    pub phase_path_groups: Option<Vec<Option<Vec<String>>>>,
    pub policyrefs: Option<Vec<Option<Text>>>,
    pub tools: Option<Tools>,
    pub output: Option<Source>,
    pub measure: Option<bool>,
    pub policy_digest: Option<bool>,
    pub json: String,
    pub all: bool,
    pub verb: Verb,
    pub files: Vec<OsString>,
    /// What the groups are called whose settings are in the lists for signatures. Those from the command line have no names.
    groups: Vec<Option<String>>,
}

impl Default for Namespace {
    fn default() -> Self {
        Self {
            positional: Vec::new(),
            summary: false,
            config: None,
            linux: None,
            os_release: None,
            cmdline: None,
            initrd: None,
            efifw: Vec::new(),
            microcode: None,
            splash: None,
            devicetree: None,
            devicetree_auto: Vec::new(),
            hwids: None,
            uname: None,
            sbat: Vec::new(),
            pcrpkey: None,
            section_arguments: Vec::new(),
            sections: Vec::new(),
            profile: None,
            join_profiles: Vec::new(),
            sign_profiles: Vec::new(),
            pcrsig: None,
            join_pcrsig: None,
            efi_arch: None,
            stub: None,
            pcr_banks: None,
            signing_engine: None,
            signing_provider: None,
            certificate_provider: None,
            signtool: None,
            sb_key: None,
            sb_cert: None,
            sb_cert_common_name: None,
            sb_certdir: "/etc/pki/pesign".into(),
            sb_cert_name: None,
            sb_cert_validity: 365 * 10,
            sign_kernel: None,
            sign_initrd_pcrs: None,
            pcr_private_keys: None,
            pcr_public_keys: None,
            pcr_certificates: None,
            phase_path_groups: None,
            policyrefs: None,
            tools: None,
            output: None,
            measure: None,
            policy_digest: None,
            json: "off".into(),
            all: false,
            verb: Verb::default(),
            files: Vec::new(),
            groups: Vec::new(),
        }
    }
}

/// What an argument is
enum Word {
    /// Not an option, or not one that anybody knows but with a space in it
    Plain(OsString),
    /// `--`
    Dashes,
    Option(Found),
    Unknown(OsString),
}

/// An option in an argument
struct Found {
    item: &'static Item,
    name: String,
    /// What is in the same argument
    explicit: Option<OsString>,
    /// Whether a `=` is in between
    separated: bool,
}

impl Found {
    fn new(item: &'static Item, name: &str) -> Self {
        Self {
            item,
            name: name.into(),
            explicit: None,
            separated: false,
        }
    }
}

fn find_item(name: &str) -> Option<&'static Item> {
    ITEMS.iter().find(|i| i.names.contains(&name))
}

/// `-1`, `-.5` and the like are not options.
fn is_negative_number(arg: &[u8]) -> bool {
    let digits = |s: &[u8]| {
        s.split(|b| *b == b'_')
            .all(|d| !d.is_empty() && d.iter().all(u8::is_ascii_digit))
    };
    let Some(number) = arg.strip_prefix(b"-") else {
        return false;
    };
    match number.iter().position(|b| *b == b'.') {
        Some(dot) => (dot == 0 || digits(&number[..dot])) && digits(&number[dot + 1..]),
        None => digits(number),
    }
}

fn classify(arg: OsString) -> Word {
    let bytes = arg.as_bytes();
    if !bytes.starts_with(b"-") || bytes.len() == 1 {
        return Word::Plain(arg);
    }
    if let Some((name, item)) = arg.to_str().and_then(|a| Some((a, find_item(a)?))) {
        return Word::Option(Found::new(item, name));
    }
    let with_value = |name: &[u8], value: &[u8], separated| {
        let name = std::str::from_utf8(name).ok()?;
        Some(Word::Option(Found {
            explicit: Some(OsStr::from_bytes(value).into()),
            separated,
            ..Found::new(find_item(name)?, name)
        }))
    };
    let long = bytes
        .iter()
        .position(|b| *b == b'=')
        .and_then(|at| with_value(&bytes[..at], &bytes[at + 1..], true));
    let short = || {
        bytes
            .split_at_checked(2)
            .filter(|(name, _)| *name != b"--")
            .and_then(|(name, value)| with_value(name, value, false))
    };
    if let Some(found) = long.or_else(short) {
        return found;
    }
    if is_negative_number(bytes) || bytes.contains(&b' ') {
        Word::Plain(arg)
    } else {
        Word::Unknown(arg)
    }
}

fn usage(prog: &str, message: &str) -> Error {
    Error::usage(format!("{prog}: error: {message}"))
}

struct Parser<'a> {
    prog: &'a str,
    ns: Namespace,
    unrecognized: Vec<OsString>,
    /// Whether help or the version was asked for, which ends everything
    done: bool,
}

impl Parser<'_> {
    fn argument_error(&self, item: &Item, message: &str) -> Error {
        usage(
            self.prog,
            &format!("argument {}: {message}", item.names.join("/")),
        )
    }

    fn set(&mut self, found: &Found, value: Option<&OsStr>) -> Result {
        let item = found.item;
        match (item.action, value) {
            (Action::Value(set), Some(value)) => {
                if !item.choices.is_empty() && !item.choices.iter().any(|c| *c == value) {
                    let choices: Vec<_> = item.choices.iter().map(|c| format!("'{c}'")).collect();
                    let message = format!(
                        "invalid choice: {} (choose from {})",
                        repr_os(value),
                        choices.join(", ")
                    );
                    return Err(self.argument_error(item, &message));
                }
                set(&mut self.ns, value).map_err(|e| self.argument_error(item, &e.message))?;
            }
            (Action::Boolean(set), _) => set(&mut self.ns, !found.name.starts_with("--no-")),
            (Action::Flag(set), _) => set(&mut self.ns),
            (Action::Version, _) => {
                println!("ukify {PROJECT_VERSION} ({GIT_VERSION})");
                self.done = true;
            }
            (Action::Help, _) => {
                crate::help::show();
                self.done = true;
            }
            (Action::Value(_), None) => {
                return Err(self.argument_error(item, "expected one argument"));
            }
        }
        Ok(())
    }

    /// Several options of one letter can be in one argument, the last one with a value.
    fn option(&mut self, mut found: Found, next: impl FnOnce() -> Option<OsString>) -> Result {
        let mut all = Vec::new();
        let value = loop {
            let takes_value = matches!(found.item.action, Action::Value(_));
            let Some(explicit) = found.explicit.take() else {
                break if takes_value { next() } else { None };
            };
            if takes_value {
                break Some(explicit);
            }
            let bytes = explicit.as_bytes();
            if found.name.starts_with("--")
                || found.separated
                || bytes.is_empty()
                || bytes[0] == b'-'
            {
                let message = format!("ignored explicit argument {}", repr_os(&explicit));
                return Err(self.argument_error(found.item, &message));
            }
            all.push(found);
            let short = [b"-", bytes].concat();
            let item = std::str::from_utf8(&short[..2])
                .ok()
                .and_then(|name| Some((name, find_item(name)?)));
            let Some((name, item)) = item else {
                self.unrecognized.push(OsString::from_vec(short));
                return self.set_all(&all);
            };
            let rest = &short[2..];
            found = Found {
                separated: rest.starts_with(b"="),
                explicit: (!rest.is_empty())
                    .then(|| OsStr::from_bytes(rest.strip_prefix(b"=").unwrap_or(rest)).into()),
                ..Found::new(item, name)
            };
        };
        if matches!(found.item.action, Action::Value(_)) && value.is_none() {
            return Err(self.argument_error(found.item, "expected one argument"));
        }
        self.set_all(&all)?;
        if self.done {
            return Ok(());
        }
        self.set(&found, value.as_deref())
    }

    fn set_all(&mut self, all: &[Found]) -> Result {
        for found in all {
            if !self.done {
                self.set(found, None)?;
            }
        }
        Ok(())
    }

    fn parse(&mut self, args: impl IntoIterator<Item = OsString>) -> Result {
        let mut dashes = false;
        let mut words = Vec::new();
        for arg in args {
            words.push(if dashes {
                Word::Plain(arg)
            } else if arg == "--" {
                dashes = true;
                Word::Dashes
            } else {
                classify(arg)
            });
        }
        // The first words that are next to each other are what the options are about, others are too much.
        let mut taken = false;
        let mut words = words.into_iter().peekable();
        while let Some(word) = words.next() {
            match word {
                Word::Plain(_) | Word::Dashes => {
                    let mut run = vec![word];
                    while let Some(word) =
                        words.next_if(|w| matches!(w, Word::Plain(_) | Word::Dashes))
                    {
                        run.push(word);
                    }
                    // The dashes themselves stand for nothing, unless nobody takes what they are among.
                    let run = run.into_iter().filter_map(|w| match w {
                        Word::Plain(arg) => Some(arg),
                        Word::Dashes => taken.then(|| "--".into()),
                        _ => None,
                    });
                    if taken {
                        self.unrecognized.extend(run);
                    } else {
                        self.ns.positional.extend(run);
                        taken = true;
                    }
                }
                Word::Unknown(arg) => self.unrecognized.push(arg),
                Word::Option(found) => {
                    self.option(found, || {
                        match words.next_if(|w| matches!(w, Word::Plain(_)))? {
                            Word::Plain(arg) => Some(arg),
                            _ => None,
                        }
                    })?;
                    if self.done {
                        return Ok(());
                    }
                }
            }
        }
        if !self.unrecognized.is_empty() {
            let all = self.unrecognized.join(OsStr::new(" "));
            let message = format!("unrecognized arguments: {}", all.to_string_lossy());
            return Err(usage(self.prog, &message));
        }
        Ok(())
    }
}

impl Namespace {
    /// Reads the command line without its first word, for a program called `prog`. None if help or the version was asked for, which is on
    /// standard output then.
    pub fn parse(prog: &str, args: impl IntoIterator<Item = OsString>) -> Result<Option<Self>> {
        let mut parser = Parser {
            prog,
            ns: Self::default(),
            unrecognized: Vec::new(),
            done: false,
        };
        parser.parse(args)?;
        if parser.done {
            return Ok(None);
        }
        let ns = parser.ns;
        // Options that nobody knows but that have a space in them
        if let Some(bad) = ns
            .positional
            .iter()
            .find(|a| a.as_bytes().starts_with(b"-"))
        {
            let name = bad.as_bytes().split(|b| *b == b'=').next();
            return Err(Error::value(format!(
                "Unknown option: {}",
                OsStr::from_bytes(name.unwrap_or_default()).to_string_lossy()
            )));
        }
        Ok(Some(ns))
    }

    /// Those from the command line get the first numbers.
    pub(crate) fn start_groups(&mut self) {
        let n = self.pcr_private_keys.as_ref().map_or(0, Vec::len);
        self.groups = vec![None; n];
    }

    /// The number of the group with that name in the lists for signatures
    pub(crate) fn group(&mut self, name: &str) -> usize {
        let found = self.groups.iter().position(|g| g.as_deref() == Some(name));
        found.unwrap_or_else(|| {
            self.groups.push(Some(name.into()));
            self.groups.len() - 1
        })
    }
}
