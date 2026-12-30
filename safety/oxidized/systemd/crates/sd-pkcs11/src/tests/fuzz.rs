use fuzz_harness::Target;

use super::remote::with_answer;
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

/// What comes from the other side of `remote:`
#[test]
#[ignore = "takes time"]
fn fuzz_pkcs11_remote() {
    let words: [&[u8]; 6] = [
        b"vsusv",
        b"aAu",
        b"au",
        b"ay",
        b"\0\0\0\x01",
        b"\xff\xff\xff\xff",
    ];
    Target::without_corpus("fuzz-pkcs11-remote")
        .seeds(super::remote::answers())
        .words(words)
        .run(with_answer);
}
