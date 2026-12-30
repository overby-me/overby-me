//! tlsfuzzer's scripts, which talk to our server: `$TLSFUZZER` has them, and a `python3` that finds what they need. Each has a number of
//! conversations, sometimes some of many by chance, and expects a certain alert if it breaks a rule.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum With {
    Rsa,
    Ecdsa,
    /// It asks for a certificate. The script has one with a RSA key.
    ClientRsa,
    ClientEcdsa,
}

/// Where rustls does not do what the script expects of a server, as the script says it. None of it lets anybody go on who has made a mistake that
/// matters: it ends the connection as well, or the rule is only about what a client should not say.
const OTHER_ALERT: &[&str] = &[
    r#""bad_certificate" does not match received "unexpected_message""#,
    r#""decode_error" does not match received "decrypt_error""#,
    r#""decode_error" does not match received "unexpected_message""#,
    r#""illegal_parameter" does not match received "decode_error""#,
    r#""illegal_parameter" does not match received "decrypt_error""#,
    r#""illegal_parameter" does not match received "handshake_failure""#,
    r#""missing_extension" does not match received "handshake_failure""#,
    r#""record_overflow" does not match received "bad_record_mac""#,
    r#""unexpected_message" does not match received "bad_record_mac""#,
    r#""unexpected_message" does not match received "decode_error""#,
    // rustls has no alert for these, and we do not say goodbye after an error.
    "Unexpected closure from peer",
    "TLSAbruptCloseError",
    "Broken pipe",
];
/// The conversation is about a group, a cipher or a signature that ours does not have, and it says so.
const NOT_THERE: &[&str] = &[
    "Unexpected message from peer: Alert(fatal, handshake_failure)",
    "Unexpected message from peer: Alert(fatal, protocol_version)",
];
const GOES_ON: &[&str] = &["Unexpected message from peer: Handshake(server_hello"];
const NOTHING: &[&str] = &["Timeout when waiting for peer message", "timed out"];
const ONE_MORE_RECORD: &[&str] = &["Unexpected message from peer: ApplicationData("];
/// We take more signatures than the script knows.
const SIGNATURES: &[&str] = &["Unexpected signature algorithms. Got: "];

/// Some scripts take 1000 conversations or so of all that they have. Always the same ones, or those that `$SEED` stands for.
const SAME_CHOICE: &str = "import random, runpy, sys; random.seed(sys.argv.pop(1)); sys.argv.pop(0); \
                           runpy.run_path(sys.argv[0], run_name='__main__')";

type Script = (
    &'static str,
    With,
    &'static [&'static str],
    &'static [&'static [&'static str]],
);

const GCM: &[&str] = &["-C", "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256"];
const DHE: &[&str] = &["-d"];
const NONE: &[&str] = &[];

/// What is said about them is how they differ from what the script expects. Two names are in pieces since their spelling is not ours.
const SCRIPTS: &[Script] = &[
    // `-C` leaves it without a cipher where it wants AES-256.
    (
        "aes-gcm-nonces",
        With::Rsa,
        GCM,
        &[&["Alert(fatal, decode_error)"]],
    ),
    ("ccs", With::Rsa, GCM, &[OTHER_ALERT]),
    (
        "certificate-malformed",
        With::ClientRsa,
        GCM,
        &[OTHER_ALERT],
    ),
    ("certificate-request", With::ClientRsa, GCM, &[SIGNATURES]),
    ("certificate-verify", With::ClientRsa, GCM, &[]),
    ("certificate-verify-malformed", With::ClientRsa, GCM, &[]),
    ("connection-abort", With::Rsa, GCM, &[]),
    ("conversation", With::Rsa, GCM, &[]),
    ("cve-2004-0079", With::Rsa, GCM, &[OTHER_ALERT]),
    ("cve-2016-6309", With::Rsa, GCM, &[]),
    ("early-application-data", With::Rsa, GCM, &[]),
    ("fuzzed-ciphertext", With::Rsa, GCM, &[]),
    ("hello-request-by-client", With::Rsa, GCM, &[]),
    ("interleaved-CKE-with-CCS", With::Rsa, GCM, &[OTHER_ALERT]),
    (
        "interleaved-application-data-and-fragmented-handshakes-in-renegotiation",
        With::Rsa,
        GCM,
        &[OTHER_ALERT, &["Alert(warning, no_renegotiation)"]],
    ),
    (
        "interleaved-application-data-in-renegotiation",
        With::Rsa,
        GCM,
        &[&["Alert(warning, no_renegotiation)"]],
    ),
    (
        "invalid-client-hello-w-record-overflow",
        With::Rsa,
        GCM,
        &[OTHER_ALERT],
    ),
    ("invalid-compression-methods", With::Rsa, GCM, &[]),
    ("invalid-content-type", With::Rsa, GCM, &[]),
    // rustls does not keep more than 65535 bytes of a handshake.
    (
        "large-hello",
        With::Rsa,
        DHE,
        &[OTHER_ALERT, &["Alert(fatal, decode_error)"]],
    ),
    ("no-mlkem-in-old-tls", With::Rsa, GCM, &[]),
    // Everybody knows uncompressed points without being told.
    (
        "point-extension",
        With::Rsa,
        GCM,
        &[&["Server did not send extension(s): ec_point_formats"]],
    ),
    // A ClientHello in one record that is too long by some bytes
    (
        "record-layer-fragmentation",
        With::Rsa,
        GCM,
        &[OTHER_ALERT, GOES_ON],
    ),
    ("renegotiation-disabled", With::Rsa, GCM, &[]),
    // Nobody should be able to connect with that.
    (
        "sslv2-connection",
        With::Rsa,
        NONE,
        &[&["Alert(fatal, decode_error)"]],
    ),
    ("sslv2-force-cipher", With::Rsa, NONE, &[]),
    ("sslv2-force-cipher-3des", With::Rsa, NONE, &[]),
    ("sslv2-force-cipher-non3des", With::Rsa, NONE, &[]),
    ("sslv2-force-export-cipher", With::Rsa, NONE, &[]),
    ("tls13-ccs", With::Rsa, NONE, &[]),
    // The certificate_authorities, which are among the extensions
    (
        "tls13-certificate-request",
        With::ClientRsa,
        NONE,
        &[SIGNATURES, &["Server sent unexpected extension(s): 47"]],
    ),
    (
        "tls13-certificate-verify",
        With::ClientRsa,
        NONE,
        &[SIGNATURES, OTHER_ALERT],
    ),
    (
        "tls13-connection-abort",
        With::Rsa,
        NONE,
        &[ONE_MORE_RECORD],
    ),
    ("tls13-conversation", With::Rsa, NONE, &[]),
    ("tls13-count-tickets", With::Rsa, &["-t", "2"], &[]),
    (
        "tls13-crfg-curves",
        With::Rsa,
        NONE,
        &[OTHER_ALERT, NOT_THERE],
    ),
    (
        "tls13-dhe-shared-secret-padding",
        With::Rsa,
        NONE,
        &[NOT_THERE],
    ),
    (
        "tls13-ecdhe-curves",
        With::Rsa,
        NONE,
        &[OTHER_ALERT, NOT_THERE],
    ),
    (
        "tls13-ecdsa-in-certificate-verify",
        With::ClientEcdsa,
        NONE,
        &[SIGNATURES, OTHER_ALERT],
    ),
    (
        "tls13-ecdsa-support",
        With::Ecdsa,
        NONE,
        &[NOT_THERE, GOES_ON],
    ),
    ("tls13-empty-alert", With::Rsa, NONE, &[OTHER_ALERT]),
    ("tls13-finished", With::Rsa, NONE, &[OTHER_ALERT]),
    ("tls13-finished-plaintext", With::Rsa, NONE, &[OTHER_ALERT]),
    ("tls13-hrr", With::Rsa, NONE, &[]),
    ("tls13-invalid-ciphers", With::Rsa, NONE, &[]),
    ("tls13-keyshare-omitted", With::Rsa, NONE, &[OTHER_ALERT]),
    // After 32 of them rustls ends the connection. It has an answer when it sends data anyway, as RFC 8446, 4.6.3, wants it.
    (
        "tls13-keyupdate",
        With::Rsa,
        NONE,
        &[OTHER_ALERT, ONE_MORE_RECORD, NOTHING],
    ),
    (
        "tls13-keyupdate-from-server",
        With::Rsa,
        NONE,
        &[ONE_MORE_RECORD],
    ),
    // Some of these are known, and cannot be empty.
    (
        "tls13-large-number-of-extensions",
        With::Rsa,
        NONE,
        &[&["Alert(fatal, decode_error)"]],
    ),
    // The version of a ClientHello says nothing if there is a list of them.
    ("tls13-legacy-version", With::Rsa, NONE, &[GOES_ON]),
    // Without a network interface it only looks at the conversation, and not at how long it takes.
    ("tls13-minerva", With::Ecdsa, NONE, &[]),
    // A second one is dropped like the first.
    ("tls13-multiple-ccs-messages", With::Rsa, NONE, &[NOTHING]),
    ("tls13-nociphers", With::Rsa, NONE, &[]),
    // It does not mind that a client also offers curves that are not for TLS 1.3.
    (
        "tls13-obsolete-curves",
        With::Rsa,
        NONE,
        &[OTHER_ALERT, NOT_THERE, GOES_ON],
    ),
    // It ends the connection after its own hello, and not instead of it.
    ("tls13-pkcs-signature", With::Rsa, NONE, &[GOES_ON]),
    (
        "tls13-record-layer-limits",
        With::Rsa,
        NONE,
        &[OTHER_ALERT, GOES_ON],
    ),
    ("tls13-record-padding", With::Rsa, NONE, &[]),
    ("tls13-rsa-signatures", With::Rsa, NONE, &[GOES_ON]),
    ("tls13-serverhello-random", With::Rsa, NONE, &[NOT_THERE]),
    (
        "tls13-session-resumption",
        With::Rsa,
        NONE,
        &[NOT_THERE, ONE_MORE_RECORD],
    ),
    // It needs no HelloRetryRequest here.
    (
        concat!("tls13-shuffled-extent", "ions"),
        With::Rsa,
        NONE,
        &[GOES_ON, &["Alert(fatal, decode_error)"]],
    ),
    (
        "tls13-signature-algorithms",
        With::Rsa,
        NONE,
        &[OTHER_ALERT, GOES_ON],
    ),
    (
        concat!("tls13-symet", "ric-ciphers"),
        With::Rsa,
        NONE,
        &[NOT_THERE],
    ),
    ("tls13-unencrypted-alert", With::Rsa, NONE, &[]),
    ("tls13-unrecognised-groups", With::Rsa, NONE, &[NOT_THERE]),
    ("tls13-version-negotiation", With::Rsa, GCM, &[NOT_THERE]),
    ("tls13-zero-content-type", With::Rsa, NONE, &[OTHER_ALERT]),
    (
        "tls13-zero-length-data",
        With::Rsa,
        NONE,
        &[OTHER_ALERT, ONE_MORE_RECORD],
    ),
    ("truncating-of-client-hello", With::Rsa, GCM, &[OTHER_ALERT]),
    ("version-numbers", With::Rsa, GCM, &[]),
    ("zero-length-data", With::Rsa, GCM, &[]),
];

/// Already the first conversation of these wants something that ours does not have.
const OTHERS: &[(&str, &[&str])] = &[
    (
        "ciphers with CBC or CCM, or without ephemeral keys on an elliptic curve",
        &[
            "SSLv3-padding",
            "TLSv1_2-rejected-without-TLSv1_2",
            "aesccm",
            "alpn-negotiation",
            "atypical-padding",
            "bleichenbacher-timing-marvin",
            "bleichenbacher-timing-pregenerate",
            "bleichenbacher-workaround",
            "certificate-verify-malformed-sig",
            "chacha20",
            "client-compatibility",
            "client-hello-max-size",
            "clienthello-md5",
            "cve-2016-2107",
            "cve-2016-7054",
            "dhe-key-share-random",
            "dhe-no-shared-secret-padding",
            "dhe-rsa-key-exchange",
            "dhe-rsa-key-exchange-signatures",
            "dhe-rsa-key-exchange-with-bad-messages",
            "downgrade-protection",
            "dsa-in-certificate-verify",
            "dsa-sig-flexibility",
            "ecdhe-padded-shared-secret",
            "ecdhe-rsa-key-exchange",
            "ecdhe-rsa-key-exchange-with-bad-messages",
            "ecdhe-rsa-key-share-random",
            "ecdsa-in-certificate-verify",
            "ecdsa-sig-flexibility",
            "eddsa-in-certificate-verify",
            "empty-extensions",
            "encrypt-then-mac",
            "encrypt-then-mac-renegotiation",
            "export-ciphers-rejected",
            "extended-master-secret-extension",
            "extended-master-secret-extension-with-client-cert",
            "extensions",
            "fallback-scsv",
            "ffdhe-expected-params",
            "ffdhe-negotiation",
            "fuzzed-MAC",
            "fuzzed-finished",
            "fuzzed-padding",
            "fuzzed-plaintext",
            "invalid-cipher-suites",
            "invalid-client-hello",
            "invalid-rsa-key-exchange-messages",
            "invalid-server-name-extension",
            "invalid-server-name-extension-resumption",
            "invalid-session-id",
            "invalid-version",
            "large-number-of-extensions",
            "legacy-renegotiation",
            "lucky13",
            "message-duplication",
            "message-skipping",
            "no-heartbeat",
            "openssl-3712",
            "renegotiation-changed-clienthello",
            "resumption-with-wrong-ciphers",
            "rsa-pss-sigs-on-certificate-verify",
            "rsa-sigs-on-certificate-verify",
            "serverhello-random",
            "session-ticket-resumption",
            "sessionID-resumption",
            "sig-algs",
            "sig-algs-renegotiation-resumption",
            "signature-algorithms",
            "ssl-death-alert",
            "sslv2hello-protocol",
            "truncating-of-finished",
            "truncating-of-kRSA-client-key-exchange",
            "unsupported-curve-fallback",
            "x25519",
        ],
    ),
    (
        "groups, keys and signatures",
        &[
            "tls13-ecdhe-brainpool-curves",
            "tls13-ecdsa-brainpool-in-certificate-verify",
            "tls13-eddsa",
            "tls13-eddsa-in-certificate-verify",
            "tls13-ffdhe-groups",
            "tls13-ffdhe-sanity",
            "tls13-mldsa-in-certificate-verify",
            "tls13-mlkem",
            "tls13-rsapss-signatures",
        ],
    ),
    (
        "heartbeats, OCSP, limits for records, early data, keys that were shared before, compressed certificates, and a client that is asked later",
        &[
            "heartbeat",
            "ocsp-stapling",
            "record-size-limit",
            "renegotiation-disabled-client-cert",
            "tls13-0rtt-garbage",
            "tls13-certificate-compression",
            "tls13-client-certificate-compression",
            "tls13-post-handshake-auth",
            "tls13-psk_dhe_ke",
            "tls13-psk_ke",
        ],
    ),
    ("a server without TLS 1.3", &["tls13-non-support"]),
    (
        "a server that takes P-256 although the client also knows P-384, which rustls prefers",
        &["tls13-lengths", "tls13-no-unknown-groups"],
    ),
    ("bytes that are no HTTP, but get an answer", &["lengths"]),
];

struct Servers {
    rsa: Server,
    ecdsa: Server,
    asking: Server,
    files: PathBuf,
}

impl Servers {
    fn start(directory: &Path) -> Self {
        let write = |name: &str, contents: &[u8]| {
            std::fs::write(directory.join(name), contents).unwrap();
        };
        let ec = pem("EC PRIVATE KEY", pki!("client-ec.sec1"));
        write(
            "rsa.key",
            pem("RSA PRIVATE KEY", pki!("client.pkcs1")).as_bytes(),
        );
        write("rsa.crt", pki!("client.crt"));
        write("ecdsa.key", ec.as_bytes());
        write("ecdsa.crt", pki!("client-ec.crt"));
        let start = |key: &str, certificate: &[u8], trust: Option<&[u8]>| {
            let tls = ServerTls::new(key.as_bytes(), certificate, trust).unwrap();
            Server::start_as(Some(tls), false, true)
        };
        let rsa = pem("PRIVATE KEY", pki!("server.pkcs8"));
        Self {
            rsa: start(&rsa, pki!("server.crt"), None),
            ecdsa: start(&ec, pki!("client-ec.crt"), None),
            asking: start(&rsa, pki!("server.crt"), Some(pki!("ca.crt"))),
            files: directory.to_owned(),
        }
    }

    fn command(&self, tests: &Path, (name, with, arguments, _): &Script) -> Command {
        let server = match with {
            With::Rsa => &self.rsa,
            With::Ecdsa => &self.ecdsa,
            With::ClientRsa | With::ClientEcdsa => &self.asking,
        };
        let mut c = Command::new("timeout");
        c.arg("300")
            .arg(tests.join("bin/python3"))
            .args(["-c", SAME_CHOICE])
            .arg(std::env::var("SEED").unwrap_or("1".into()))
            .arg(tests.join(format!("scripts/test-{name}.py")))
            .args(["-h", "127.0.0.1", "-p", &server.address.port().to_string()])
            .args(*arguments)
            .current_dir(&self.files);
        let key = match with {
            With::Rsa | With::Ecdsa => return c,
            With::ClientRsa => "rsa",
            With::ClientEcdsa => "ecdsa",
        };
        c.args(["-k", &format!("{key}.key"), "-c", &format!("{key}.crt")]);
        c
    }
}

#[test]
#[ignore = "needs $TLSFUZZER"]
fn scripts_of_tlsfuzzer() {
    let tests = PathBuf::from(std::env::var_os("TLSFUZZER").expect("$TLSFUZZER"));
    let there: BTreeSet<String> = std::fs::read_dir(tests.join("scripts"))
        .unwrap()
        .filter_map(|e| {
            let name = e.unwrap().file_name().into_string().unwrap();
            let name = name.strip_prefix("test-")?.strip_suffix(".py")?;
            Some(name.to_owned())
        })
        .collect();
    let others = OTHERS.iter().flat_map(|(_, names)| *names);
    let known: BTreeSet<String> = SCRIPTS
        .iter()
        .map(|(name, ..)| name)
        .chain(others)
        .map(|n| (*n).to_owned())
        .collect();
    assert_eq!(known, there);

    let directory = std::env::temp_dir().join(format!("tlsfuzzer-{}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let servers = Servers::start(&directory);
    let next = Mutex::new(SCRIPTS.iter());
    let results = Mutex::new((0, 0, 0, Vec::new()));
    let work = || {
        loop {
            let Some(script) = next.lock().unwrap().next() else {
                break;
            };
            let (name, _, _, differences) = script;
            let output = servers.command(&tests, script).output().unwrap();
            let text =
                String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
            let count = |what: &str| -> usize {
                let line = text.lines().rev().find_map(|l| l.strip_prefix(what));
                line.and_then(|n| n.trim().parse().ok()).unwrap_or(0)
            };
            // Some are meant to fail.
            let (passed, failed) = (count("PASS:") + count("XFAIL:"), count("FAIL:"));
            let is_known = |line: &str| {
                differences
                    .iter()
                    .any(|d| d.iter().any(|d| line.contains(d)))
            };
            let (mut conversation, mut errors, mut unknown) = ("", 0, Vec::new());
            for line in text.lines() {
                if let Some(name) = line.strip_suffix(" ...") {
                    conversation = name;
                } else if line.contains("Error: ") {
                    errors += 1;
                    if !is_known(line) {
                        unknown.push(format!("{conversation}: {line}"));
                    }
                }
            }
            // Without any conversation, or with a mistake in the script
            let strange = passed + failed == 0
                || failed > 0 && errors == 0
                || output.status.success() != (failed == 0);
            let mut r = results.lock().unwrap();
            println!("{name}: {passed} passed, {failed} differ");
            r.0 += passed;
            r.1 += failed;
            r.2 += usize::from(failed == 0);
            if strange || !unknown.is_empty() {
                r.3.push(format!("{name}: {unknown:#?}"));
            }
        }
    };
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(work);
        }
    });
    let (passed, failed, clean, unknown) = results.into_inner().unwrap();
    println!(
        "{} scripts, {} apply, {clean} of them as expected; {passed} conversations as expected, {failed} differ",
        there.len(),
        SCRIPTS.len()
    );
    drop(servers);
    std::fs::remove_dir_all(directory).unwrap();
    assert!(unknown.is_empty(), "{unknown:#?}");
    assert_eq!([there.len(), SCRIPTS.len()], [168, 71]);
}
