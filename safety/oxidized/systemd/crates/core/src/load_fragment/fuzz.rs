//! Upstream's `fuzz-unit-file.c`, see `fuzz-harness`.

use fuzz_harness::{Target, corpus_files};
use sd_basic::log::fuzz_setup_logging;
use sd_basic::unit_def::UnitType;

use super::*;
use crate::manager::tests::test_manager;
use crate::manager_dump::manager_dump;
use crate::unit::unit_new_for_name;
use crate::unit_serialize::unit_dump;

/// Input as the target wants it, with the type of the unit in the first line.
fn with_type(name: &str, data: &[u8]) -> Vec<u8> {
    let suffix = name.rsplit('.').next().unwrap_or_default();
    [suffix.as_bytes(), b"\n", data].concat()
}

/// What upstream's `generate-directives.py` makes: each setting of a type, without a value.
fn directives(type_: &str) -> Vec<u8> {
    let mut items = String::new();
    unit_dump_config_items(&mut items);
    let mut text = format!("{type_}\n");
    let mut wanted = false;
    for line in items.lines() {
        if let Some(section) = line.strip_prefix('[') {
            let section = section.trim_end_matches(']').to_lowercase();
            wanted = section == type_
                || (type_ == "service" && ["unit", "install"].contains(&section.as_str()));
        }
        if wanted {
            let end = line.find('=').map_or(line.len(), |i| i + 1);
            text.push_str(&line[..end]);
            text.push('\n');
        }
    }
    text.into()
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_unit_file() {
    fuzz_setup_logging();
    let types = [
        "automount",
        "mount",
        "path",
        "scope",
        "service",
        "slice",
        "socket",
        "swap",
        "timer",
    ];
    // These have a value for most of the settings.
    let units = corpus_files("../test-execute")
        .into_iter()
        .chain(corpus_files("../units"));
    Target::new("fuzz-unit-file")
        .seeds(types.map(directives))
        .seeds(units.map(|(name, data)| with_type(&name, &data)))
        .run(|data| {
            let (first, rest) =
                data.split_at(data.iter().position(|b| *b == b'\n').unwrap_or(data.len()));
            let Some(t) = std::str::from_utf8(first)
                .ok()
                .and_then(UnitType::from_string)
            else {
                return;
            };
            let mut m = test_manager();
            let u = unit_new_for_name(&mut m, &format!("a.{t}")).unwrap();
            let _ = parse_builtin(&mut m, u, rest);
            unit_dump(&mut m, u, &mut String::new(), "");
            manager_dump(&mut m, &mut String::new(), &[], ">>>");
        });
}
