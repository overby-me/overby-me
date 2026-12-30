//! Makes `pcre2_util/tables.rs` from the files of Unicode. `$UNICODE_DATA` is the directory of UnicodeData.txt, with `extracted`,
//! `auxiliary` and `emoji` in it.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::ops::RangeInclusive;
use std::path::PathBuf;

const N_CHARS: usize = 0x11_0000;

/// The properties that PCRE2 knows, in addition to `ASCII`. The others of Unicode are errors.
#[rustfmt::skip]
const FLAGS: [&str; 56] = [
    "ASCII_Hex_Digit", "Alphabetic", "Bidi_Control", "Bidi_Mirrored", "Case_Ignorable", "Cased", "Changes_When_Casefolded",
    "Changes_When_Casemapped", "Changes_When_Lowercased", "Changes_When_Titlecased", "Changes_When_Uppercased", "Dash",
    "Default_Ignorable_Code_Point", "Deprecated", "Diacritic", "Emoji", "Emoji_Component", "Emoji_Modifier", "Emoji_Modifier_Base",
    "Emoji_Presentation", "Extended_Pictographic", "Extender", "Grapheme_Base", "Grapheme_Extend", "Grapheme_Link", "Hex_Digit",
    "IDS_Binary_Operator", "IDS_Trinary_Operator", "IDS_Unary_Operator", "ID_Compat_Math_Continue", "ID_Compat_Math_Start",
    "ID_Continue", "ID_Start", "Ideographic", "InCB", "Join_Control", "Logical_Order_Exception", "Lowercase", "Math",
    "Modifier_Combining_Mark", "Noncharacter_Code_Point", "Pattern_Syntax", "Pattern_White_Space",
    "Prepended_Concatenation_Mark", "Quotation_Mark", "Radical", "Regional_Indicator", "Sentence_Terminal", "Soft_Dotted",
    "Terminal_Punctuation", "Unified_Ideograph", "Uppercase", "Variation_Selector", "White_Space", "XID_Continue", "XID_Start",
];

/// In the order of `Break` in `unicode.rs`. What follows from others there is not in the table.
const BREAKS: [&str; 13] = [
    "Other",
    "CR",
    "LF",
    "Control",
    "Extend",
    "Prepend",
    "SpacingMark",
    "L",
    "V",
    "T",
    "Regional_Indicator",
    "ZWJ",
    "Extended_Pictographic",
];

pub fn read(name: &str) -> String {
    let path = PathBuf::from(std::env::var("UNICODE_DATA").expect("UNICODE_DATA is not set"));
    std::fs::read_to_string(path.join(name)).unwrap()
}

fn code(s: &str) -> u32 {
    u32::from_str_radix(s, 16).unwrap()
}

/// The code points of a line, and what is said about them.
fn entry(line: &str) -> Option<(RangeInclusive<u32>, Vec<&str>)> {
    let line = line.split('#').next().unwrap().trim();
    let mut fields = line.split(';').map(str::trim);
    let range = fields.next().filter(|s| !s.is_empty())?;
    let (first, last) = range.split_once("..").unwrap_or((range, range));
    Some((code(first)..=code(last), fields.collect()))
}

fn entries(text: &str) -> impl Iterator<Item = (RangeInclusive<u32>, Vec<&str>)> {
    text.lines().filter_map(entry)
}

/// Those of a file with aliases that belong to a property, or all of them. The first field is left out.
pub fn aliases(text: &str, property: Option<&str>) -> Vec<Vec<String>> {
    let lines = text.lines().map(|l| l.split('#').next().unwrap().trim());
    lines
        .filter(|l| !l.is_empty())
        .filter_map(|l| {
            let fields: Vec<String> = l.split(';').map(|f| f.trim().to_owned()).collect();
            match property {
                Some(p) if fields[0] != p => None,
                Some(_) => Some(fields[1..].to_vec()),
                None => Some(fields),
            }
        })
        .collect()
}

/// Without what does not matter in a name
pub fn loose(name: &str) -> String {
    name.replace(['_', '-', ' '], "").to_ascii_lowercase()
}

/// One value for each code point. The defaults for ranges are in comments that say `@missing`.
fn values<T: Clone>(file: &str, default: T, value: impl Fn(&[&str]) -> Option<T>) -> Vec<T> {
    let text = read(file);
    let mut all = vec![default; N_CHARS];
    let missing = text
        .lines()
        .filter_map(|l| entry(l.strip_prefix("# @missing: ")?));
    for (range, fields) in missing.chain(entries(&text)) {
        if let Some(v) = value(&fields) {
            range.for_each(|c| all[c as usize] = v.clone());
        }
    }
    all
}

/// The first code point of each range, shifted, and its value.
fn ranges(values: &[u32], shift: u32) -> Vec<String> {
    let mut all = Vec::new();
    for (c, v) in values.iter().enumerate() {
        assert!(*v < 1 << shift);
        if c == 0 || values[c - 1] != *v {
            all.push(format!("{:#x}", (c as u32) << shift | v));
        }
    }
    all
}

fn position<S: AsRef<str>>(names: &[S], name: &str) -> u32 {
    let same = |n: &S| loose(n.as_ref()) == loose(name);
    let at = names.iter().position(same);
    at.unwrap_or_else(|| panic!("{name}")) as u32
}

fn number(out: &mut Vec<u8>, mut n: u32) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

fn array(out: &mut String, comment: &str, name: &str, kind: &str, items: &[String]) {
    let n = items.len();
    write!(
        out,
        "\n/// {comment}\n#[rustfmt::skip]\npub static {name}: [{kind}; {n}] = ["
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

/// Of `FLAGS`: which code points have it, as numbers of those that do not and those that do in turn
fn flags() -> (Vec<String>, Vec<u8>) {
    let mut has: BTreeMap<String, Vec<bool>> = BTreeMap::new();
    for file in [
        "PropList.txt",
        "DerivedCoreProperties.txt",
        "emoji/emoji-data.txt",
        // As in PCRE2, which leaves out those that are mirrored but have no counterpart
        "BidiMirroring.txt",
    ] {
        for (range, fields) in entries(&read(file)) {
            let name = if file == "BidiMirroring.txt" {
                "Bidi_Mirrored"
            } else {
                fields[0]
            };
            let has = has
                .entry(name.into())
                .or_insert_with(|| vec![false; N_CHARS]);
            range.for_each(|c| has[c as usize] = true);
        }
    }
    let mut data = Vec::new();
    let mut offsets = Vec::new();
    for flag in FLAGS {
        offsets.push(data.len().to_string());
        let mut from = 0;
        for run in has[flag].chunk_by(|a, b| a == b) {
            if from == 0 && run[0] {
                number(&mut data, 0);
            }
            from += run.len();
            // The rest does not have it.
            if from < N_CHARS || run[0] {
                number(&mut data, run.len() as u32);
            }
        }
    }
    offsets.push(data.len().to_string());
    (offsets, data)
}

/// The simple foldings of case, as runs of characters with the same distance to what they are folded to
fn folds() -> Vec<String> {
    let mut runs: Vec<(u32, u32, u32, i32)> = Vec::new();
    for (range, fields) in entries(&read("CaseFolding.txt")) {
        if !matches!(fields[0], "C" | "S") {
            continue;
        }
        let c = *range.start();
        let delta = code(fields[1]) as i32 - c as i32;
        if let Some((start, n, step, d)) = runs.last_mut()
            && *d == delta
            && *n < 1024
        {
            let last = *start + (*n - 1) * *step;
            let distance = c - last;
            if distance <= 2 && (*n == 1 || distance == *step) {
                *step = distance;
                *n += 1;
                continue;
            }
        }
        runs.push((c, 1, 1, delta));
    }
    runs.iter()
        .map(|(start, n, step, delta)| {
            format!("({:#x}, {delta})", start << 11 | (n - 1) << 1 | (step - 1))
        })
        .collect()
}

fn tables() -> String {
    let property_values = read("PropertyValueAliases.txt");
    let mut names: BTreeMap<String, u16> = BTreeMap::new();
    let mut name = |s: &str, kind: u16, value: usize| {
        let old = names.insert(loose(s), kind << 8 | value as u16);
        assert!(
            old.is_none_or(|old| old == (kind << 8 | value as u16)),
            "{s}"
        );
    };

    let categories: Vec<String> = aliases(&property_values, Some("gc"))
        .iter()
        .map(|a| a[0].clone())
        .filter(|a| a.len() == 2 && a != "LC")
        .collect();
    for (i, c) in "CLMNPSZ".chars().enumerate() {
        name(&c.to_string(), 0, i);
    }
    let specials = [
        "any", "lc", "l&", "xan", "xsp", "xps", "xwd", "xuc", "ascii",
    ];
    let ids = [0, 1, 1, 2, 3, 3, 4, 5, 6];
    for (s, i) in specials.into_iter().zip(ids) {
        name(s, 1, i);
    }
    for (i, c) in categories.iter().enumerate() {
        name(c, 2, i);
    }
    let script_aliases: Vec<Vec<String>> = aliases(&property_values, Some("sc"))
        .into_iter()
        // No character has it.
        .filter(|a| a[0] != "Hrkt")
        .collect();
    for (i, s) in script_aliases.iter().enumerate() {
        s.iter().for_each(|s| name(s, 3, i));
    }
    let bidi: Vec<Vec<String>> = aliases(&property_values, Some("bc"));
    for (i, b) in bidi.iter().enumerate() {
        name(&format!("bidi{}", b[0]), 4, i);
    }
    let properties = aliases(&read("PropertyAliases.txt"), None);
    for (i, flag) in FLAGS.iter().enumerate() {
        if *flag == "InCB" {
            name(flag, 5, i);
            continue;
        }
        let all = properties.iter().find(|a| a[1] == *flag).unwrap();
        all.iter().for_each(|a| name(a, 5, i));
    }

    let category = |f: &[&str]| Some(position(&categories, f[0]));
    let category = values("extracted/DerivedGeneralCategory.txt", 0, |f| {
        if f[0] == "Unassigned" {
            category(&["Cn"])
        } else {
            category(f)
        }
    });
    let script_of = |name: &str| {
        let same = |a: &Vec<String>| a.iter().any(|a| loose(a) == loose(name));
        script_aliases.iter().position(same).unwrap() as u32
    };
    let script = values("Scripts.txt", 0, |f| Some(script_of(f[0])));
    let bidi_of = |f: &[&str]| {
        let same = |b: &Vec<String>| b.iter().any(|b| loose(b) == loose(f[0]));
        bidi.iter().position(same).map(|i| i as u32)
    };
    let bidi_class = values("extracted/DerivedBidiClass.txt", 0, bidi_of);

    // The place in the lists, of which each has its length first. At 0 is the one of all others.
    let mut lists = vec![0u8];
    let mut known: BTreeMap<Vec<u8>, u32> = BTreeMap::new();
    let mut extensions = vec![0; N_CHARS];
    for (range, fields) in entries(&read("ScriptExtensions.txt")) {
        let mut list: Vec<u8> = fields[0].split(' ').map(|s| script_of(s) as u8).collect();
        list.sort_unstable();
        let at = *known.entry(list.clone()).or_insert_with(|| {
            lists.push(list.len() as u8);
            lists.extend(&list);
            (lists.len() - list.len() - 1) as u32
        });
        range.for_each(|c| extensions[c as usize] = at);
    }

    let is_pictograph = values("emoji/emoji-data.txt", 0, |f| {
        (f[..] == ["Extended_Pictographic"]).then(|| position(&BREAKS, f[0]))
    });
    let mut breaks = values("auxiliary/GraphemeBreakProperty.txt", 0, |f| {
        Some(match f[0] {
            "LV" | "LVT" => 0,
            name => position(&BREAKS, name),
        })
    });
    for (b, p) in breaks.iter_mut().zip(is_pictograph) {
        if p != 0 {
            assert_eq!(*b, 0);
            *b = p;
        }
    }

    let text = read("PropList.txt");
    let version = text.lines().next().unwrap();
    let version = version
        .strip_prefix("# PropList-")
        .and_then(|v| v.strip_suffix(".txt"))
        .unwrap();
    let mut out = format!(
        "// @generated from the data files of Unicode {version} by `tests/pcre2_unicode.rs`, see docs/TESTING.md. Their license is in
// LICENSE-unicode.

/// The names of the general categories, two letters each
pub const CATEGORY_NAMES: &str = \"{}\";
",
        categories.concat()
    );
    for s in [
        "Bopomofo",
        "Common",
        "Han",
        "Hangul",
        "Hiragana",
        "Inherited",
        "Katakana",
        "Unknown",
    ] {
        writeln!(
            out,
            "pub const {}: u8 = {};",
            s.to_uppercase(),
            script_of(s)
        )
        .unwrap();
    }
    let n_scripts = script_aliases.len();
    writeln!(out, "pub const N_SCRIPTS: usize = {n_scripts};").unwrap();
    let all: Vec<&str> = names.keys().map(String::as_str).collect();
    writeln!(
        out,
        "\n/// All names of properties, in lower case and without separators\n#[rustfmt::skip]\npub static NAMES: &str = \"\\"
    )
    .unwrap();
    let mut line = String::from("   ");
    for n in all {
        if line.len() + n.len() > 116 {
            writeln!(out, "{line} \\").unwrap();
            line = String::from("   ");
        }
        write!(line, " {n}").unwrap();
    }
    writeln!(out, "{line}\";").unwrap();
    let items: Vec<String> = names.values().map(|v| format!("{v:#x}")).collect();
    array(
        &mut out,
        "What they stand for: the kind and the value",
        "MEANINGS",
        "u16",
        &items,
    );
    let start = "The first character of each range, and in the lower 8 bits";
    array(
        &mut out,
        &format!("{start} its general category"),
        "CATEGORIES",
        "u32",
        &ranges(&category, 8),
    );
    array(
        &mut out,
        &format!("{start} its script"),
        "SCRIPTS",
        "u32",
        &ranges(&script, 8),
    );
    array(
        &mut out,
        &format!("{start} its `Bidi_Class`"),
        "BIDI",
        "u32",
        &ranges(&bidi_class, 8),
    );
    array(
        &mut out,
        &format!("{start} its `Break`"),
        "BREAKS",
        "u32",
        &ranges(&breaks, 8),
    );
    let comment = "The first character of each range, and in the lower 11 bits where in `SCRIPT_LISTS` its other scripts are";
    array(
        &mut out,
        comment,
        "SCRIPT_EXTENSIONS",
        "u32",
        &ranges(&extensions, 11),
    );
    let items: Vec<String> = lists.iter().map(ToString::to_string).collect();
    array(
        &mut out,
        "The length of each list, and what is in it",
        "SCRIPT_LISTS",
        "u8",
        &items,
    );
    let comment = "The first character of a run, less than 1024 more as 10 bits, and whether it is every second character. Then the distance
/// to what they are folded to.";
    array(&mut out, comment, "FOLDS", "(u32, i32)", &folds());
    let (offsets, data) = flags();
    array(
        &mut out,
        "Where in `FLAGS` each property begins, and the end",
        "FLAG_OFFSETS",
        "u16",
        &offsets,
    );
    let items: Vec<String> = data.iter().map(ToString::to_string).collect();
    let comment = "How many characters do not have the property, how many do, and so on. Numbers have 7 bits for each byte, the lowest first.";
    array(&mut out, comment, "FLAGS", "u8", &items);
    out
}

/// With `$WRITE_TABLES` it writes the file instead.
#[test]
#[ignore = "needs $UNICODE_DATA"]
fn tables_are_from_these_files() {
    let tables = tables();
    if std::env::var_os("WRITE_TABLES").is_some() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/pcre2_util/tables.rs");
        std::fs::write(path, tables).unwrap();
    } else {
        assert!(
            include_str!("../pcre2_util/tables.rs") == tables,
            "tables.rs is not from these files"
        );
    }
}
