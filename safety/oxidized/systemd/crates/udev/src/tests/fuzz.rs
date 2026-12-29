//! Upstream's `fuzz-udev-rules.c`, `fuzz-udev-rule-parse-value.c` and `fuzz-link-parser.c`, see `fuzz-harness`.

use crate::link_config::{LinkConfigContext, link_load_one};
use crate::udev_def::ResolveNameTiming;
use crate::udev_rules::{udev_rule_parse_value, udev_rules_new, udev_rules_parse_file};
use fuzz_harness::{Target, corpus_files, text};
use sd_basic::Errno;
use sd_basic::conf_files::{ConfFilesFlags, conf_file_new};
use sd_basic::log::fuzz_setup_logging;
use sd_basic::tmpfile_util::tempfn_random;

fn temporary() -> String {
    let dir = std::env::temp_dir();
    tempfn_random(&format!("{}/fuzz-udev", dir.display()), None).unwrap()
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_udev_rules() {
    fuzz_setup_logging();
    let path = temporary();
    Target::new("fuzz-udev-rules").run(|data| {
        std::fs::write(&path, data).unwrap();
        let mut rules = udev_rules_new(ResolveNameTiming::Early);
        let c = conf_file_new(&path, None, ConfFilesFlags::REGULAR).unwrap();
        match udev_rules_parse_file(&mut rules, &c, false) {
            Ok(_) => {}
            Err(e) => assert_eq!(e, Errno::ENOBUFS),
        }
    });
    std::fs::remove_file(path).unwrap();
}

#[test]
#[ignore = "takes long"]
fn fuzz_udev_rule_parse_value() {
    Target::without_corpus("fuzz-udev-rule-parse-value")
        .seeds([
            "\"valid operand\"",
            "\"va'l\\'id\\\"op\\\"erand\"",
            "e\"\\x1b\\n\"",
            "ie\"a\"",
            "\"\", X",
        ])
        .run(|data| {
            let s = text(data);
            if let Ok((_, rest, _)) = udev_rule_parse_value(&s) {
                assert!(s.ends_with(rest) && rest.len() + 1 < s.len());
            }
        });
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_link_parser() {
    fuzz_setup_logging();
    let units = corpus_files("../test-network/conf")
        .into_iter()
        .filter(|(name, _)| name.ends_with(".link"));
    let path = temporary();
    Target::new("fuzz-link-parser")
        .seeds(units.map(|(_, data)| data))
        .run(|data| {
            std::fs::write(&path, data).unwrap();
            let _ = link_load_one(&mut LinkConfigContext::default(), &path);
        });
    std::fs::remove_file(path).unwrap();
}
