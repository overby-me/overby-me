//! Makes `tables.rs` from the files of Unicode, and runs their tests. `$UNICODE_DATA` is the directory of UnicodeData.txt,
//! with `extracted` in it, `$UNICODE_IDNA` that of IdnaMappingTable.txt and `$IDNA_TEST` the path of IdnaTestV2.txt.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;
use std::path::PathBuf;

use crate::normalize::nfc;
use crate::properties::{Status, properties};
use crate::{Error, Mode, to_ascii};

fn read(variable: &str, name: &str) -> String {
    let path = PathBuf::from(std::env::var(variable).unwrap()).join(name);
    std::fs::read_to_string(path).unwrap()
}

fn code(s: &str) -> u32 {
    u32::from_str_radix(s, 16).unwrap()
}

/// The lines without comments: the code points, and what is said about them.
fn entries(text: &str) -> impl Iterator<Item = (std::ops::RangeInclusive<u32>, Vec<&str>)> {
    text.lines().filter_map(|line| {
        let line = line.split('#').next().unwrap().trim();
        let mut fields = line.split(';').map(str::trim);
        let range = fields.next().filter(|s| !s.is_empty())?;
        let (first, last) = range.split_once("..").unwrap_or((range, range));
        Some((code(first)..=code(last), fields.collect()))
    })
}

/// The first property of each code point, or the default.
fn property(name: &str, default: &str) -> Vec<String> {
    let mut all = vec![String::from(default); 0x11_0000];
    for (range, fields) in entries(&read("UNICODE_DATA", name)) {
        for c in range {
            all[c as usize] = fields[0].into();
        }
    }
    all
}

struct Mapping {
    status: &'static str,
    to: String,
}

fn never_normalized() -> HashSet<u32> {
    entries(&read("UNICODE_DATA", "DerivedNormalizationProps.txt"))
        .filter(|(_, fields)| fields[..2.min(fields.len())] == ["NFC_QC", "N"])
        .flat_map(|(range, _)| range)
        .collect()
}

fn mappings() -> Vec<Mapping> {
    let never = never_normalized();
    let mut all: Vec<_> = std::iter::repeat_with(|| Mapping {
        status: "Disallowed",
        to: String::new(),
    })
    .take(0x11_0000)
    .collect();
    for (range, fields) in entries(&read("UNICODE_IDNA", "IdnaMappingTable.txt")) {
        let status = match (fields[0], fields.get(2)) {
            ("valid", None) => "Valid",
            ("valid", Some(_)) => "ValidOnlyInUts46",
            ("ignored", _) => "Ignored",
            ("mapped", _) => "Mapped",
            ("deviation", _) => "Deviation",
            ("disallowed", _) => "Disallowed",
            (other, _) => panic!("{other}"),
        };
        let to: String = fields
            .get(1)
            .map(|to| {
                to.split_whitespace()
                    .map(|c| char::from_u32(code(c)).unwrap())
                    .collect()
            })
            .unwrap_or_default();
        // A dot is no sign, but separates labels.
        let has_sign = to
            .contains(|c: char| c.is_ascii() && !c.is_ascii_alphanumeric() && c != '-')
            && !to.contains('.');
        for c in range {
            let status = match status {
                "Mapped" if never.contains(&c) => "MappedAndDecomposed",
                "Mapped" if has_sign => "MappedToSign",
                status => status,
            };
            all[c as usize] = Mapping {
                status,
                to: to.clone(),
            };
        }
    }
    all
}

/// The numbers for `RANGES`, and the classes that they point to.
fn ranges(mappings: &[Mapping]) -> (Vec<String>, Vec<String>) {
    let bidi = property("extracted/DerivedBidiClass.txt", "L");
    let joining = property("extracted/DerivedJoiningType.txt", "U");
    let category = property("extracted/DerivedGeneralCategory.txt", "Cn");
    let combining = property("extracted/DerivedCombiningClass.txt", "0");

    let mut classes: Vec<String> = Vec::new();
    let mut ranges: Vec<(u32, usize)> = Vec::new();
    for (c, mapping) in mappings.iter().enumerate() {
        let status = mapping.status;
        let is_mark = category[c].starts_with('M');
        let combining = &combining[c];
        // The others never get as far as being asked for more.
        let class = if status.starts_with("Valid") || matches!(status, "Deviation" | "MappedToSign")
        {
            let bidi = match bidi[c].as_str() {
                "L" => "L",
                "R" => "R",
                "AL" => "Al",
                "AN" => "An",
                "EN" => "En",
                "ES" | "CS" | "ET" | "ON" | "BN" => "Neutral",
                "NSM" => "Nsm",
                _ => "Other",
            };
            let joining = match joining[c].as_str() {
                "L" => "Left",
                "R" => "Right",
                "D" => "Dual",
                "T" => "Transparent",
                "U" | "C" => "None",
                other => panic!("{other}"),
            };
            format!("class({status}, Bidi::{bidi}, {joining}, {is_mark}, {combining})")
        } else {
            format!("class({status}, Bidi::Other, None, {is_mark}, {combining})")
        };
        let class = classes.iter().position(|c| *c == class).unwrap_or_else(|| {
            classes.push(class);
            classes.len() - 1
        });
        if ranges.last().is_none_or(|(_, last)| *last != class) {
            ranges.push((c as u32, class));
        }
    }
    assert!(classes.len() <= 256);
    let ranges = ranges
        .iter()
        .map(|(c, class)| format!("{:#x}", c << 8 | *class as u32))
        .collect();
    (ranges, classes)
}

/// The entries of `MAPPED`, and its text.
fn mapped(mappings: &[Mapping]) -> (Vec<String>, String) {
    let mut text = String::new();
    let mut mapped: Vec<(u32, u32)> = Vec::new();
    for (c, mapping) in mappings.iter().enumerate() {
        if !mapping.status.starts_with("Mapped") && mapping.status != "Deviation" {
            continue;
        }
        let c = c as u32;
        let mut chars = mapping.to.chars();
        let to = if let (Some(to), None) = (chars.next(), chars.next()) {
            u32::from(to)
        } else {
            let at = text.find(&mapping.to).unwrap_or_else(|| {
                text.push_str(&mapping.to);
                text.len() - mapping.to.len()
            });
            1 << 31 | (mapping.to.len() as u32) << 24 | at as u32
        };
        // What is between two characters with the same distance is not mapped, and nobody asks for it.
        if let Some((start, last)) = mapped.last()
            && *last < 1 << 31
            && to < 1 << 31
            && to.wrapping_sub(c) == last.wrapping_sub(*start)
        {
            continue;
        }
        mapped.push((c, to));
    }
    let mapped = mapped
        .iter()
        .map(|(c, to)| format!("({c:#x}, {to:#x})"))
        .collect();
    (mapped, text)
}

/// Pairs that the normalization form C joins: the result, the first and the second part.
fn composed() -> Vec<(u32, u32, u32)> {
    let mut excluded = vec![false; 0x11_0000];
    for (range, fields) in entries(&read("UNICODE_DATA", "DerivedNormalizationProps.txt")) {
        if fields[0] == "Full_Composition_Exclusion" {
            range.for_each(|c| excluded[c as usize] = true);
        }
    }
    let mut composed = Vec::new();
    for (range, fields) in entries(&read("UNICODE_DATA", "UnicodeData.txt")) {
        let c = *range.start();
        if let Some((a, b)) = fields[4].split_once(' ')
            && !fields[4].starts_with('<')
            && !excluded[c as usize]
        {
            composed.push((c, code(a), code(b)));
        }
    }
    composed
}

fn array(out: &mut String, name: &str, kind: &str, items: &[String]) {
    write!(
        out,
        "\n#[rustfmt::skip]\npub static {name}: [{kind}; {}] = [",
        items.len()
    )
    .unwrap();
    let mut width = usize::MAX;
    for item in items {
        if width.saturating_add(item.len() + 2) > 118 {
            out.push_str("\n   ");
            width = 3;
        }
        write!(out, " {item},").unwrap();
        width += item.len() + 2;
    }
    out.push_str("\n];\n");
}

fn tables() -> String {
    let mappings = mappings();
    let (ranges, classes) = ranges(&mappings);
    let (mapped, text) = mapped(&mappings);
    let composed = composed();
    let mut by_parts: Vec<_> = (0..composed.len()).collect();
    by_parts.sort_by_key(|i| (composed[*i].1, composed[*i].2));
    let version = read("UNICODE_IDNA", "IdnaMappingTable.txt");
    let version = version
        .lines()
        .find_map(|line| line.strip_prefix("# Version: "))
        .unwrap();

    let mut out = format!(
        "// @generated from the data files of Unicode {version} by `tests/unicode.rs`, see docs/TESTING.md. Their license is in
// LICENSE-unicode.

use crate::properties::Joining::{{self, *}};
use crate::properties::Status::{{self, *}};
use crate::properties::{{Bidi, Properties}};

const fn class(
    status: Status,
    bidi: Bidi,
    joining: Joining,
    is_mark: bool,
    combining_class: u8,
) -> Properties {{
    Properties {{
        status,
        bidi,
        joining,
        is_mark,
        combining_class,
    }}
}}
"
    );
    array(&mut out, "CLASSES", "Properties", &classes);
    out.push_str(
        "\n/// The first character of each range, and the index of its class in the lower 8 bits.",
    );
    array(&mut out, "RANGES", "u32", &ranges);
    out.push_str(
        "\n/// Characters that are mapped, and to what: another one, which goes up along with them until the next entry, or, with
/// the highest bit, 7 bits for the length and 24 for the place in `MAPPED_TEXT`.",
    );
    array(&mut out, "MAPPED", "(u32, u32)", &mapped);
    out.push_str("\n/// UTF-8");
    let bytes: Vec<_> = text.bytes().map(|b| b.to_string()).collect();
    array(&mut out, "MAPPED_TEXT", "u8", &bytes);
    out.push_str("\n/// 21 bits each: a character, and the two that it is made of.");
    let items: Vec<_> = composed
        .iter()
        .map(|(c, a, b)| {
            format!(
                "{:#x}",
                u64::from(*c) << 42 | u64::from(*a) << 21 | u64::from(*b)
            )
        })
        .collect();
    array(&mut out, "COMPOSED", "u64", &items);
    out.push_str("\n/// The entries of `COMPOSED` in the order of what they are made of.");
    let items: Vec<_> = by_parts.iter().map(ToString::to_string).collect();
    array(&mut out, "COMPOSED_BY_PARTS", "u16", &items);
    out
}

/// With `$WRITE_TABLES` it writes the file instead.
#[test]
#[ignore = "needs $UNICODE_DATA and $UNICODE_IDNA"]
fn tables_are_from_these_files() {
    let tables = tables();
    if std::env::var_os("WRITE_TABLES").is_some() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/tables.rs");
        std::fs::write(path, tables).unwrap();
    } else {
        // The first line has the version.
        assert_eq!(
            include_str!("../tables.rs").lines().next(),
            tables.lines().next()
        );
        assert!(
            include_str!("../tables.rs") == tables,
            "tables.rs is another one"
        );
    }
}

/// `normalize.rs` counts on it that a name has only characters that a normalization leaves alone or that it knows.
#[test]
#[ignore = "needs $UNICODE_DATA and $UNICODE_IDNA"]
fn mapping_leaves_nothing_for_the_normalization_but_pairs() {
    let never = never_normalized();
    assert!(never.len() > 1000);
    for c in never {
        let status = properties(char::from_u32(c).unwrap()).status;
        assert!(
            matches!(status, Status::MappedAndDecomposed | Status::Disallowed),
            "{c:x}"
        );
    }
    for mapping in mappings() {
        for c in mapping.to.chars() {
            let status = properties(c).status;
            // In the transitional mode "ß" is an error, see `map()`.
            let is_valid = matches!(status, Status::Valid | Status::ValidOnlyInUts46);
            assert!(is_valid || c == 'ß', "{c:?}");
        }
    }
}

#[test]
#[ignore = "needs $UNICODE_DATA"]
fn normalization_test() {
    let is_there = |s: &String| {
        s.chars().all(|c| {
            matches!(
                properties(c).status,
                Status::Valid | Status::ValidOnlyInUts46 | Status::Deviation
            )
        })
    };
    let (mut run, mut left_out) = (0, 0);
    for line in read("UNICODE_DATA", "NormalizationTest.txt").lines() {
        let line = line.split('#').next().unwrap();
        let fields: Vec<String> = line
            .split(';')
            .take(5)
            .map(|field| {
                field
                    .split_whitespace()
                    .filter_map(|c| u32::from_str_radix(c, 16).ok().and_then(char::from_u32))
                    .collect()
            })
            .collect();
        let [source, composed, decomposed, _, _] = &fields[..] else {
            continue;
        };
        if !is_there(source) || !is_there(decomposed) {
            left_out += 1;
            continue;
        }
        for text in [source, composed, decomposed] {
            let r: String = nfc(text.chars().collect()).into_iter().collect();
            assert_eq!(r, *composed, "{text:?}");
        }
        run += 1;
    }
    println!("{run} lines, {left_out} with characters that are never in a name left out");
    assert!(run > 10_000);
}

/// `\uXXXX` and `\x{XXXX}`
pub fn unescape(s: &str) -> Option<String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some((before, after)) = rest.split_once('\\') {
        out.push_str(before);
        let (number, after) = if let Some(after) = after.strip_prefix("x{") {
            after.split_once('}')?
        } else {
            after.strip_prefix('u')?.split_at(4)
        };
        out.push(char::from_u32(code(number))?);
        rest = after;
    }
    Some(out + rest)
}

/// What [`Mode`] and the library leave out of UTS #46: whether the directions of all labels fit together, empty labels,
/// the length of the first of them, and all signs in ASCII in labels without other characters.
#[test]
#[ignore = "needs $IDNA_TEST"]
fn idna_test() {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut count = |what| *counts.entry(what).or_default() += 1;
    let mut bad = 0;
    let test = std::fs::read_to_string(std::env::var("IDNA_TEST").unwrap()).unwrap();
    for line in test.lines() {
        let line = line.split('#').next().unwrap();
        let fields: Vec<_> = line.split(';').map(str::trim).collect();
        let [
            source,
            unicode,
            unicode_status,
            ascii,
            ascii_status,
            ascii_t,
            status_t,
        ] = fields[..]
        else {
            continue;
        };
        let text = |s: &str| {
            if s == "\"\"" {
                Some(String::new())
            } else {
                unescape(s)
            }
        };
        let Some(source) = text(source) else {
            count("not UTF-8");
            continue;
        };
        let or = |s, default: &String| {
            if s == "" {
                Some(default.clone())
            } else {
                text(s)
            }
        };
        let or_status = |s, default| if s == "" { default } else { s };
        let Some(unicode) = or(unicode, &source) else {
            count("not UTF-8");
            continue;
        };
        let ascii = or(ascii, &unicode).unwrap();
        let ascii_status = or_status(ascii_status, or_status(unicode_status, "[]"));
        let expected = [
            (Mode::Nontransitional, &ascii, ascii_status),
            (
                Mode::Transitional,
                &or(ascii_t, &ascii).unwrap(),
                or_status(status_t, ascii_status),
            ),
        ];
        for (mode, expected, status) in expected {
            let r = to_ascii(&source, mode);
            // Empty labels, and U1: the rules of STD 3, which nobody asks for.
            let errors: Vec<_> = status
                .trim_matches(['[', ']'])
                .split(", ")
                .filter(|e| !e.is_empty() && !matches!(*e, "A4_1" | "X4_2" | "A4_2" | "U1"))
                .collect();
            let what = match (&r, errors.is_empty()) {
                (Ok(r), true) if r == expected => "converted as expected",
                (Err(_), false) => "refused as expected",
                (Ok(_), false) if errors.iter().all(|e| e.starts_with('B')) => {
                    "accepted with other directions"
                }
                (Ok(_), false)
                    if mode == Mode::Transitional
                        && errors.iter().all(|e| e.starts_with(['B', 'C'])) =>
                {
                    "accepted with joiners"
                }
                (Ok(_), false)
                    if errors
                        .iter()
                        .all(|e| *e == "V7" || mode == Mode::Transitional && *e != "V6")
                        && unicode.contains(|c| properties(c).status == Status::MappedToSign) =>
                {
                    "accepted with what is mapped to a sign"
                }
                (Err(Error::Deviates), true) => "refused for a mapping to ß",
                (Err(Error::Disallowed), true) if mode == Mode::Nontransitional => {
                    "refused by IDNA 2008"
                }
                (Err(Error::RoundTrip | Error::BadPunycode), true) if status.contains("U1") => {
                    "refused for a sign in ASCII"
                }
                (Err(Error::NameTooBig | Error::LabelTooBig | Error::PunycodeTooBig), true)
                    if status.contains("A4") =>
                {
                    "refused for its length"
                }
                _ => {
                    println!("{mode:?} {source:?}: {r:?}, expected {expected:?} {status}");
                    bad += 1;
                    "WRONG"
                }
            };
            count(what);
        }
    }
    println!("{counts:#?}");
    assert_eq!(bad, 0);
}
