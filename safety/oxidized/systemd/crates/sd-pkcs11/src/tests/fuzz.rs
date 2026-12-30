use fuzz_harness::Target;

use super::remote::{read, with_answer};
use crate::{For, Uri, config};

#[test]
#[ignore = "takes time"]
fn fuzz_pkcs11_uri() {
    Target::without_corpus("fuzz-pkcs11-uri")
        .seeds([
            "pkcs11:token=The%20Label;serial=3333;model=Deluxe;manufacturer=Me",
            "pkcs11:id=%54%45%53%54%00;object=x;type=private;slot-id=5;library-version=2.101",
            "pkcs11:slot-description=x;library-description=y?pin-value=1&module-name=z&vendor=%00",
        ])
        .words([
            ";",
            "?",
            "&",
            "=",
            "%",
            "pin-source",
            "module-path",
            "object-type",
        ])
        .run(|data| {
            let Ok(uri) = Uri::parse(&fuzz_harness::text(data), For::ANY) else {
                return;
            };
            // What is written can be read, and is the same then.
            let s = uri.to_string();
            let again = Uri::parse(&s, For::ANY).unwrap();
            assert_eq!(again.to_string(), s);
        });
}

#[test]
#[ignore = "takes time"]
fn fuzz_pkcs11_config() {
    Target::without_corpus("fuzz-pkcs11-config")
        .seeds([
            "module: x.so\nenable-in: a, b\npriority: 4\n",
            "# comment\nuser-config: merge\n\nremote: |a 'b c' \\\"d\n",
        ])
        .words(["-----BEGIN ", "[", ":", "disable-in", "managed", "yes"])
        .run(|data| {
            if let Ok(settings) = config::parse(data, "fuzz") {
                config::is_enabled(&settings, b"b");
            }
        });
}

const WORDS: [&[u8]; 9] = [
    b"vsusv",
    b"aAu",
    b"au",
    b"ay",
    b"uMuaA",
    b"uufA",
    b"\0\0\0\x01",
    b"\x7f\xff\xff\xff",
    b"\xff\xff\xff\xff",
];

/// What comes from the side with the module
#[test]
#[ignore = "takes time"]
fn fuzz_pkcs11_remote() {
    let answers = super::remote::answers();
    // The first byte says which function has asked.
    let seeds = (0..12).flat_map(|f| answers.iter().map(move |a| [&[f][..], a].concat()));
    Target::without_corpus("fuzz-pkcs11-remote")
        .seeds(answers.iter().cloned().chain(seeds))
        .words(WORDS)
        .run(|data| {
            read(data);
            with_answer(data);
        });
}

/// What comes from the side that uses it
#[test]
#[ignore = "takes time"]
fn fuzz_pkcs11_serve() {
    Target::without_corpus("fuzz-pkcs11-serve")
        .seeds(super::serve::requests())
        .words(WORDS)
        .run(super::serve::with_request);
}
