//! Names of any kind, see `fuzz-harness`.

use fuzz_harness::{Target, text};

use crate::cases::NAMES;
use crate::{Mode, to_ascii, to_unicode};

#[test]
#[ignore = "takes long"]
fn fuzz_idn() {
    Target::without_corpus("fuzz-idn")
        .seeds(NAMES.iter().map(|(name, ..)| name))
        .words([
            "xn--", "\u{200d}", "\u{94d}", "\u{3002}", "\u{df}", "\u{5d0}", "\u{661}", "\u{301}",
            "\u{ad}",
        ])
        .run(|data| {
            let name = text(data);
            let _ = to_unicode(&name);
            for mode in [Mode::Nontransitional, Mode::Transitional] {
                let Ok(ascii) = to_ascii(&name, mode) else {
                    continue;
                };
                // It is a name in its final form.
                assert!(ascii.is_ascii());
                if mode == Mode::Nontransitional {
                    assert_eq!(to_ascii(&ascii, mode).as_ref(), Ok(&ascii));
                }
                let _ = to_unicode(&ascii);
            }
        });
}
