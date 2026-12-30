//! Damaged files of xkeyboard-config, see `fuzz-harness`.

use std::path::Path;

use fuzz_harness::Target;
use sd_basic::tmpfile_util::mkdtemp_malloc;

use crate::cases::{CHANGES, FILES, NAMES, write};
use crate::tests::paths;
use crate::{Names, check_names};

fn check(dir: &Path, layout: &str, variant: &str, options: &str) {
    let names = Names {
        layout,
        variant,
        options,
        ..Names::default()
    };
    let _ = check_names(&names, paths(dir), &|message| drop(message));
}

/// The number of a file in `FILES`, and what it has in it instead.
fn input(name: &str, text: &str) -> Vec<u8> {
    let i = FILES.iter().position(|(n, _)| *n == name).unwrap_or(0);
    [&[i as u8], text.as_bytes()].concat()
}

/// Whether the files that it includes are next to it. Nobody knows what happens if others are opened.
fn stays_inside(text: &[u8]) -> bool {
    let has = |line: &[u8], word: &[u8]| line.windows(word.len()).any(|w| w == word);
    !has(text, b"..")
        && !text
            .split(|b| *b == b'\n')
            .any(|line| has(line, b"include") && line.iter().any(|b| b"/%".contains(b)))
}

#[test]
#[ignore = "takes long"]
fn fuzz_xkb() {
    let dir = mkdtemp_malloc(None).unwrap();
    let dir = Path::new(&dir);
    write(dir, &[]);
    let all = FILES.iter().map(|(name, text)| input(name, text));
    Target::without_corpus("fuzz-xkb")
        .seeds(all.chain(CHANGES.iter().map(|(name, text, _)| input(name, text))))
        .run(|data| {
            let Some((i, text)) = data.split_first() else {
                return;
            };
            if !stays_inside(text) {
                return;
            }
            let (name, original) = FILES[usize::from(*i) % FILES.len()];
            std::fs::write(dir.join(name), text).unwrap();
            check(dir, "us,de", ",", "ctrl:nocaps,all:layouts");
            std::fs::write(dir.join(name), original).unwrap();
        });
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "takes long"]
fn fuzz_xkb_names() {
    let dir = mkdtemp_malloc(None).unwrap();
    let dir = Path::new(&dir);
    write(dir, &[]);
    let seeds = NAMES
        .iter()
        .map(|(layout, variant, options, _)| format!("{layout}\0{variant}\0{options}"));
    Target::without_corpus("fuzz-xkb-names")
        .seeds(seeds)
        .words([
            "us",
            "de",
            "intl",
            "ctrl:nocaps",
            "!",
            "+",
            "|",
            ":2",
            "(",
            ")",
        ])
        .run(|data| {
            let text = String::from_utf8_lossy(data);
            let mut fields = text.split('\0');
            let mut next = || fields.next().unwrap_or_default();
            let (layout, variant, options) = (next(), next(), next());
            if [layout, variant, options].iter().all(|s| !s.contains("..")) {
                check(dir, layout, variant, options);
            }
        });
    std::fs::remove_dir_all(dir).unwrap();
}
