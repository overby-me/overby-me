//! Upstream's `fuzz-bus-match.c` and `fuzz-bus-message.c`, see `fuzz-harness`.

use crate::{DumpFlags, MatchRule, Message};
use fuzz_harness::{Target, text};
use sd_basic::Errno;
use sd_basic::log::fuzz_setup_logging;

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_bus_match() {
    fuzz_setup_logging();
    let mut m = Message::new_signal("/foo/bar", "bar.x", "waldo").unwrap();
    m.append_args(&(
        "one",
        "two",
        "/prefix/three",
        "prefix.four",
        ["pi", "pa", "po"],
    ))
    .unwrap();
    m.seal(1, 0).unwrap();

    Target::new("fuzz-bus-match").run(|data| {
        for line in data.split(|b| *b == b'\n') {
            match MatchRule::parse(&text(line)) {
                Ok(rule) => {
                    let _ = rule.to_string();
                    let _ = rule.scope();
                    let _ = rule.matches(&m);
                }
                Err(e) => assert_eq!(e, Errno::EINVAL),
            }
        }
    });
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_bus_message() {
    fuzz_setup_logging();
    Target::new("fuzz-bus-message").run(|data| {
        let m = match Message::from_buffer(data.to_vec(), Vec::new(), false, None) {
            Ok(m) => m,
            Err(e) => {
                assert_eq!(e, Errno::EBADMSG);
                return;
            }
        };
        let _ = m.dump(DumpFlags::WITH_HEADER);
        let _ = m.dump_json(DumpFlags::WITH_HEADER);
        m.rewind(true).unwrap();
    });
}
