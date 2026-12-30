//! The settings as Python shows them, for `--summary`: `pprint.pprint()`, whose lines are not longer than 80 characters if that can be helped.

use std::ffi::OsStr;
use std::path::Path;

use crate::options::{Namespace, Source, Verb};
use crate::python::{repr, repr_os, splitlines};
use crate::section::Section;

const WIDTH: usize = 80;

enum Shown {
    /// What cannot be divided
    Atom(String),
    Text(String),
    List(Vec<Shown>),
    Dict(Vec<(String, Shown)>),
    /// Of a class with fields
    Object(&'static str, Vec<(&'static str, Shown)>),
}

fn join<'a, T: 'a>(items: &'a [T], show: impl FnMut(&'a T) -> String) -> String {
    items.iter().map(show).collect::<Vec<_>>().join(", ")
}

impl Shown {
    fn repr(&self) -> String {
        match self {
            Self::Atom(s) => s.clone(),
            Self::Text(s) => repr(s),
            Self::List(l) => format!("[{}]", join(l, Self::repr)),
            Self::Dict(d) => format!(
                "{{{}}}",
                join(d, |(k, v)| format!("{}: {}", repr(k), v.repr()))
            ),
            Self::Object(name, fields) => {
                format!(
                    "{name}({})",
                    join(fields, |(k, v)| format!("{k}={}", v.repr()))
                )
            }
        }
    }

    /// Appends it to a line that has `indent` characters, and leaves room for `behind` more.
    fn write(&self, out: &mut String, indent: usize, behind: usize) {
        let line = self.repr();
        if line.chars().count() + indent + behind <= WIDTH {
            out.push_str(&line);
            return;
        }
        let next = |out: &mut String, indent: usize| {
            out.push_str(",\n");
            out.push_str(&" ".repeat(indent));
        };
        let is_last = |i: usize, n: usize| i + 1 == n;
        match self {
            Self::Atom(s) => out.push_str(s),
            Self::Text(s) => write_text(out, s, indent, behind),
            Self::List(l) => {
                out.push('[');
                for (i, element) in l.iter().enumerate() {
                    let last = is_last(i, l.len());
                    element.write(out, indent + 1, if last { behind + 1 } else { 1 });
                    if !last {
                        next(out, indent + 1);
                    }
                }
                out.push(']');
            }
            Self::Dict(d) => {
                out.push('{');
                for (i, (key, value)) in d.iter().enumerate() {
                    let last = is_last(i, d.len());
                    let key = format!("{}: ", repr(key));
                    out.push_str(&key);
                    let column = indent + 1 + key.chars().count();
                    value.write(out, column, if last { behind + 1 } else { 1 });
                    if !last {
                        next(out, indent + 1);
                    }
                }
                out.push('}');
            }
            Self::Object(name, fields) => {
                out.push_str(&format!("{name}("));
                let indent = indent + name.len() + 1;
                for (i, (key, value)) in fields.iter().enumerate() {
                    let last = is_last(i, fields.len());
                    out.push_str(&format!("{key}="));
                    value.write(out, indent + key.len() + 1, if last { behind } else { 1 });
                    if !last {
                        next(out, indent);
                    }
                }
                out.push(')');
            }
        }
    }
}

/// A long text is divided into several, at the end of a line or between words.
fn write_text(out: &mut String, s: &str, indent: usize, behind: usize) {
    let mut parts: Vec<String> = Vec::new();
    let lines = splitlines(s, true);
    for (i, line) in lines.iter().enumerate() {
        let last_line = i + 1 == lines.len();
        let room = |last: bool| {
            WIDTH
                .saturating_sub(indent)
                .saturating_sub(if last { behind } else { 0 })
        };
        if repr(line).chars().count() <= room(last_line) {
            parts.push(repr(line));
            continue;
        }
        // The space behind a word belongs to it.
        let mut words: Vec<&str> = Vec::new();
        let mut rest = *line;
        while !rest.is_empty() {
            let word = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let space = rest[word..]
                .find(|c: char| !c.is_whitespace())
                .unwrap_or(rest.len() - word);
            let (word, behind) = rest.split_at(word + space);
            words.push(word);
            rest = behind;
        }
        let mut part = String::new();
        for (j, word) in words.iter().enumerate() {
            let longer = format!("{part}{word}");
            if repr(&longer).chars().count() > room(last_line && j + 1 == words.len())
                && !part.is_empty()
            {
                parts.push(repr(&part));
                part = (*word).into();
            } else {
                part = longer;
            }
        }
        parts.push(repr(&part));
    }
    out.push_str(&parts.join(&format!("\n{}", " ".repeat(indent))));
}

fn none() -> Shown {
    Shown::Atom("None".into())
}

fn boolean(b: bool) -> Shown {
    Shown::Atom(if b { "True" } else { "False" }.into())
}

fn text(s: &OsStr) -> Shown {
    s.to_str()
        .map_or_else(|| Shown::Atom(repr_os(s)), |s| Shown::Text(s.into()))
}

fn path(p: &Path) -> Shown {
    Shown::Atom(format!("PosixPath({})", repr_os(p.as_os_str())))
}

fn source(s: &Source) -> Shown {
    match s {
        Source::Text(s) => text(s),
        Source::Path(p) => path(p),
    }
}

fn maybe<T>(value: Option<&T>, show: impl FnOnce(&T) -> Shown) -> Shown {
    value.map_or_else(none, show)
}

fn list<T>(values: &[T], show: impl FnMut(&T) -> Shown) -> Shown {
    Shown::List(values.iter().map(show).collect())
}

fn section(s: &Section) -> Shown {
    Shown::Object(
        "Section",
        vec![
            ("name", Shown::Text(s.name.clone())),
            ("content", maybe(s.content.as_ref(), |p| path(p))),
            (
                "tmpfile",
                maybe(s.tmpfile.as_ref(), |t| {
                    Shown::Atom(format!(
                        "<_TemporaryFileWrapper file=<_io.TextIOWrapper name={} mode='wt' encoding='UTF-8'>>",
                        repr_os(t.path().as_os_str())
                    ))
                }),
            ),
            ("measure", boolean(s.measure)),
            (
                "output_mode",
                maybe(s.output_mode.as_ref(), |m| Shown::Text(m.clone())),
            ),
        ],
    )
}

fn settings(ns: &Namespace) -> Vec<(&'static str, Shown)> {
    let texts = |l: &Vec<_>| list(l, |s: &std::ffi::OsString| text(s));
    let keys = |l: &Option<Vec<_>>| {
        maybe(l.as_ref(), |l| {
            list(l, |s: &Option<_>| {
                maybe(s.as_ref(), |s: &std::ffi::OsString| text(s))
            })
        })
    };
    let maybe_text = |s: &Option<std::ffi::OsString>| maybe(s.as_ref(), |s| text(s));
    let maybe_path = |p: &Option<std::path::PathBuf>| maybe(p.as_ref(), |p| path(p));
    let maybe_source = |s: &Option<Source>| maybe(s.as_ref(), source);
    let paths = |l: &[std::path::PathBuf]| list(l, |p| path(p));
    let string = |s: &String| Shown::Text(s.clone());
    let strings = |l: &Vec<String>| list(l, string);
    let verb = match ns.verb {
        Verb::Build => "build",
        Verb::Genkey => "genkey",
        Verb::Inspect => "inspect",
    };
    vec![
        ("all", boolean(ns.all)),
        ("certificate_provider", maybe_text(&ns.certificate_provider)),
        ("cmdline", maybe_source(&ns.cmdline)),
        ("devicetree", maybe_path(&ns.devicetree)),
        ("devicetree_auto", paths(&ns.devicetree_auto)),
        ("efi_arch", maybe_text(&ns.efi_arch)),
        ("efifw", paths(&ns.efifw)),
        ("files", texts(&ns.files)),
        ("hwids", maybe_text(&ns.hwids)),
        ("initrd", maybe(ns.initrd.as_ref(), |l| paths(l))),
        ("join_pcrsig", maybe_text(&ns.join_pcrsig)),
        ("join_profiles", texts(&ns.join_profiles)),
        ("json", string(&ns.json)),
        ("linux", maybe_path(&ns.linux)),
        ("measure", maybe(ns.measure.as_ref(), |b| boolean(*b))),
        ("microcode", maybe_path(&ns.microcode)),
        ("os_release", maybe_source(&ns.os_release)),
        ("output", maybe_source(&ns.output)),
        ("pcr_banks", maybe(ns.pcr_banks.as_ref(), strings)),
        ("pcr_certificates", keys(&ns.pcr_certificates)),
        ("pcr_private_keys", keys(&ns.pcr_private_keys)),
        ("pcr_public_keys", keys(&ns.pcr_public_keys)),
        ("pcrpkey", maybe_path(&ns.pcrpkey)),
        ("pcrsig", maybe_source(&ns.pcrsig)),
        (
            "phase_path_groups",
            maybe(ns.phase_path_groups.as_ref(), |l| {
                list(l, |g| maybe(g.as_ref(), strings))
            }),
        ),
        (
            "policy_digest",
            maybe(ns.policy_digest.as_ref(), |b| boolean(*b)),
        ),
        ("policyrefs", keys(&ns.policyrefs)),
        ("profile", maybe_source(&ns.profile)),
        ("sb_cert", maybe_source(&ns.sb_cert)),
        ("sb_cert_common_name", maybe_text(&ns.sb_cert_common_name)),
        ("sb_cert_name", maybe_text(&ns.sb_cert_name)),
        (
            "sb_cert_validity",
            Shown::Atom(ns.sb_cert_validity.to_string()),
        ),
        ("sb_certdir", text(&ns.sb_certdir)),
        ("sb_key", maybe_source(&ns.sb_key)),
        ("sbat", texts(&ns.sbat)),
        ("sections", list(&ns.sections, section)),
        ("sections_by_name", sections_by_name(ns)),
        (
            "sign_initrd_pcrs",
            maybe(ns.sign_initrd_pcrs.as_ref(), |b| boolean(*b)),
        ),
        (
            "sign_kernel",
            maybe(ns.sign_kernel.as_ref(), |b| boolean(*b)),
        ),
        ("sign_profiles", texts(&ns.sign_profiles)),
        ("signing_engine", maybe_text(&ns.signing_engine)),
        ("signing_provider", maybe_text(&ns.signing_provider)),
        ("signtool", maybe_text(&ns.signtool)),
        ("splash", maybe_path(&ns.splash)),
        ("stub", maybe_source(&ns.stub)),
        ("summary", boolean(ns.summary)),
        ("tools", maybe(ns.tools.as_ref(), |t| paths(&t.0))),
        ("uname", maybe_text(&ns.uname)),
        ("verb", Shown::Text(verb.into())),
    ]
}

/// Sorted by the name, of which the last one counts.
fn sections_by_name(ns: &Namespace) -> Shown {
    let mut names: Vec<&str> = ns.sections.iter().map(|s| s.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    let by_name = names.into_iter().filter_map(|name| {
        let last = ns.sections.iter().rfind(|s| s.name == name)?;
        Some((name.to_owned(), section(last)))
    });
    Shown::Dict(by_name.collect())
}

pub fn summary(ns: &Namespace) -> String {
    let settings = settings(ns)
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect();
    let mut out = String::new();
    Shown::Dict(settings).write(&mut out, 0, 0);
    out
}
