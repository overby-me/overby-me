//! BoringSSL's own tests: its runner, which speaks TLS with every mistake one can think of, with `examples/boringssl_shim.rs` on the other
//! side. `$BORINGSSL_TESTS` has the runner, and the program that takes the place of ours for BoringSSL itself.
//!
//! The runner compares what each side ends with. The text of our errors is not that of BoringSSL's, so the alert has to do.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use sd_basic::json::Value;

/// Of 0.20261105.0, which has 2,759 more for what is not TLS over TCP, and 2,972 for programs that let another process do the handshake
const ALL: usize = 5349;
/// For the runner. These would take half of the time.
const LEFT_OUT: &str = r#"{"DisabledTests": {"*DTLS*": "", "*QUIC*": "", "*-Hints*": ""}}"#;
/// Our program says of the others that it lacks what they are about. The crates of `CRYPTO=rust` do not read keys of ML-DSA either.
const TRIED: usize = if cfg!(crypto_in_rust) { 2019 } else { 2025 };

/// What they are about is not there, or not by the default of BoringSSL. `*` stands for anything.
const NOT_FOR_US: [(&str, &[&str]); 10] = [
    (
        "TLS 1.0 and 1.1",
        &[
            "*TLS1",
            "*TLS1-*",
            "*TLS11",
            "*TLS11-*",
            "RSAKeyUsage-*TLS1*",
            "NoSSL3-*",
            // The last ones have no TLS 1.2 in the ClientHello.
            "ConflictingVersionNegotiation",
            "FallbackSCSV",
            "ServerAuth-SHA1-Fallback-*",
            "*Extensions-ClientHello-TLS12",
        ],
    ),
    (
        "RSA without Diffie-Hellman, and CBC",
        &[
            "*RSA_WITH_AES_*",
            "*ECDSA_WITH_AES_*_CBC_*",
            "Basic-Server-RSA-*",
            "MaxCBCPadding",
            "NoCommonCurves",
            "NoCommonSignatureAlgorithms-TLS12-Fallback",
            "Resume-Server-CipherNotPreferred",
            "SendClientVersion-RSA",
        ],
    ),
    (
        "signatures with SHA-1 and ML-DSA",
        &[
            "*-Sign*_SHA1-TLS12",
            "*-Verify*_SHA1-TLS12",
            "Client-SignDefault-ML-DSA-*",
            "*-RSA_PKCS1_SHA256_LEGACY-*",
        ],
    ),
    (
        "Ed25519 and P-521 are off by default in BoringSSL, and it asks for ML-KEM. Ours does as OpenSSL",
        &[
            "Ed25519DefaultDisable-*",
            "*-VerifyDefault-Ed25519-*",
            "*-VerifyDefault-ECDSA_P521_*",
            "VerifyPreferences-*",
            "PostQuantumEnabledByDefault*",
        ],
    ),
    (
        "extensions that ours does not know, and therefore does not read",
        &[
            "*TrustAnchors-*",
            "PAKE-Extension-Duplicate",
            "ServerCertificateType-*",
            "DuplicateCertCompressionExt-TLS12",
            "TLS-ECH-Server-ECHInner*",
            "TLS13-Client-*TicketFlags",
            "RejectEmptyCertificateAuthorities-*",
            "GREASE-Server-TLS13",
        ],
    ),
    (
        "old versions of Java, which BoringSSL knows by their ClientHello. The runner does not take our signatures with SHA-512 either",
        &["*JDK11*"],
    ),
    (
        "sessions of TLS 1.2 in tickets: our server only gives them numbers",
        &[
            "CorruptTicket-TLS-TLS12",
            "TicketSessionIDLength-33-TLS-TLS12",
            "Resume-Server-TLS12-TLS1*",
        ],
    ),
    (
        "a server that ends the handshake without a certificate. Ours answers 401 as libmicrohttpd does",
        &["RequireAnyClientCertificate-TLS1*"],
    ),
    (
        "SSL_shutdown(), which wants no more data. Ours reads on",
        &["Shutdown-Shim-ApplicationData*"],
    ),
    (
        "a client that has not asked for OCSP, and one that has not learnt which group the server likes",
        &[
            "SendUnsolicitedOCSPOnCertificate-TLS13",
            "TLS13-HelloRetryRequest-Client-*",
            "SendHelloRetryRequest-2-TLS13",
        ],
    ),
];

/// They end the connection like BoringSSL, but say something else.
const OTHER_ALERT: [&str; 9] = [
    // `illegal_parameter`, not `decode_error`
    "DuplicateExtension*",
    // `bad_certificate`, not `decode_error`
    "GarbageCertificate-*",
    // `certificate_unknown`, not `handshake_failure`. It has the first with another function of its library.
    "CertificateVerificationFail-Client-*",
    // `handshake_failure`, not `missing_extension`
    "MissingKeyShare-Server-TLS13",
    "NoSupportedCurves-TLS13",
    // `illegal_parameter`, not `bad_record_mac`
    "SkipEarlyData-SecondClientHelloEarlyData-TLS13",
    // Encrypted already, while the runner has no key yet
    "TrailingDataWithFinished-*Client-TLS13",
    // `no_renegotiation` as a warning: the runner goes on waiting.
    "Renegotiate-Server-Forbidden",
    "Renegotiate-Client-Forbidden-1",
];

/// BoringSSL ends the connection, rustls goes on. None of it changes who is at the other end or what he says.
const LENIENT: [&str; 7] = [
    // The first bytes of a record, which mean nothing any more
    "CheckRecordVersion-TLS12",
    // Records without anything and warnings, by turns. Each kind alone has a limit.
    "AlternateTooManyEmptyRecordsAndWarningAlerts",
    // The server has not said that it takes the kind of certificate that it gets, or that it has.
    "CheckClientCertificateTypes",
    "CheckLeafCurve",
    "CheckECDSACurve-TLS12",
    // A new handshake in a connection is declined with a warning.
    "Renegotiate-Client-No*",
    // The second ClientHello has no session any more: a full handshake follows.
    "Resume-Server-OmitAllPSKsOnSecondClientHello",
];

fn matches(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = name.strip_prefix(first) else {
        return false;
    };
    let mut parts: Vec<_> = parts.collect();
    let Some(last) = parts.pop() else {
        return rest.is_empty();
    };
    for part in parts {
        match rest.split_once(part) {
            Some((_, r)) => rest = r,
            None => return false,
        }
    }
    rest.ends_with(last)
}

/// What has become of each test
fn run(shim: &Path) -> (BTreeMap<String, String>, String) {
    let tests = PathBuf::from(std::env::var_os("BORINGSSL_TESTS").expect("$BORINGSSL_TESTS"));
    // Both tests may run at the same time.
    let name = shim.file_name().unwrap().display();
    let results = std::env::temp_dir().join(format!("{name}-{}.json", std::process::id()));
    let config = results.with_extension("config");
    std::fs::write(&config, LEFT_OUT).unwrap();
    let output = Command::new(tests.join("bin/runner.test"))
        .arg("-shim-config")
        .arg(&config)
        .arg("-shim-path")
        .arg(shim)
        .arg("-handshaker-path")
        .arg(tests.join("bin/handshaker"))
        .arg("-json-output")
        .arg(&results)
        .args(["-loose-errors", "-allow-unimplemented", "-pipe"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    let json = std::fs::read_to_string(&results).unwrap_or_else(|e| panic!("{e}: {text}"));
    std::fs::remove_file(&results).unwrap();
    std::fs::remove_file(&config).unwrap();
    let json: Value = json.parse().unwrap();
    let all = json["tests"].as_object().unwrap().iter();
    let all = all.map(|(name, v)| (name.to_string(), v["actual"].as_str().unwrap().to_owned()));
    (all.collect(), text)
}

fn with(results: &BTreeMap<String, String>, what: &str) -> BTreeSet<String> {
    let names = results.iter().filter(|(_, r)| *r == what);
    names.map(|(n, _)| n.clone()).collect()
}

#[test]
#[ignore = "needs $BORINGSSL_TESTS"]
fn runner_of_boringssl() {
    let shim = std::env::current_exe()
        .unwrap()
        .ancestors()
        .map(|d| d.join("examples/boringssl_shim"))
        .find(|p| p.exists())
        .expect("build the examples first");
    let (results, text) = run(&shim);
    let mut failed = with(&results, "FAIL");
    let passed = with(&results, "PASS");
    println!("{} passed, {} failed", passed.len(), failed.len());

    let mut useless = Vec::new();
    let mut take = |patterns: &[&str]| {
        let mut n = 0;
        for p in patterns {
            let before = failed.len();
            failed.retain(|name| !matches(p, name));
            if failed.len() == before {
                useless.push((*p).to_owned());
            }
            n += before - failed.len();
        }
        n
    };
    let mut others = 0;
    for (why, patterns) in NOT_FOR_US {
        let n = take(patterns);
        println!("{n:6} {why}");
        others += n;
    }
    let differences = [take(&OTHER_ALERT), take(&LENIENT)];
    println!("{differences:?} with another alert, and more lenient");
    let of_these = text.split("\nFAILED (").skip(1);
    let of_these = of_these.filter(|t| failed.iter().any(|name| t.starts_with(name)));
    assert!(failed.is_empty(), "{}", of_these.collect::<String>());
    if cfg!(crypto_in_rust) {
        useless.retain(|p| !p.contains("ML-DSA"));
    }
    assert!(useless.is_empty(), "{useless:?}");
    let applies = passed.len() + differences[0] + differences[1];
    assert_eq!(results.len(), ALL);
    assert_eq!(applies + others, TRIED);
    assert_eq!([applies, passed.len()], [1430, 1399]);
}

#[test]
#[ignore = "needs $BORINGSSL_TESTS"]
fn runner_of_boringssl_with_itself() {
    let tests = PathBuf::from(std::env::var_os("BORINGSSL_TESTS").expect("$BORINGSSL_TESTS"));
    let (results, text) = run(&tests.join("bin/bssl_shim"));
    assert_eq!(with(&results, "PASS").len(), ALL, "{text}");
    assert_eq!(results.len(), ALL);
}
