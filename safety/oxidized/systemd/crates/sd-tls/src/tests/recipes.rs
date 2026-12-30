//! The certificates and verdicts of OpenSSL's `test_verify`: `$OPENSSL_TESTS` is the directory `test` of its sources. The recipe is a
//! program in Perl that calls `verify(CERTIFICATE, PURPOSE, TRUSTED, UNTRUSTED, OPTIONS...)`, mostly with names in quotes.

use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;

use crate::provider::algorithms;
use crate::references::{self, Rules};
use crate::tls::now_seconds;
use crate::x509::rust::{Certificate, OID_SERVER_AUTH, TrustStore};

struct Case {
    certificate: String,
    purpose: String,
    trusted: Vec<String>,
    untrusted: Vec<String>,
    options: Vec<String>,
    is_good: bool,
}

/// All that is in quotes, or in `qw()`
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut rest = text;
    while let Some(i) = rest.find(['"', '(']) {
        let list = rest[i..].starts_with('(');
        let end = if list { ')' } else { '"' };
        let (inside, after) = rest[i + 1..].split_once(end).unwrap();
        if list {
            words.extend(inside.split_whitespace().map(str::to_owned));
        } else {
            words.push(inside.to_owned());
        }
        rest = after;
    }
    words
}

fn cases(recipe: &str) -> Vec<Case> {
    let mut cases = Vec::new();
    for (i, _) in recipe.match_indices("verify(") {
        let before = recipe[..i].trim_end();
        // One is inside of a function that waits for the program to fail.
        let fails = before
            .rsplit_once("ok(")
            .is_some_and(|b| b.0.trim_end().ends_with("sub {"));
        let is_good = !before.ends_with('!') && !fails;
        let before = before.trim_end_matches('!').trim_end();
        if !(before.ends_with("ok(") || before.ends_with("ok_nofips(")) {
            continue;
        }
        let mut depth = 0;
        let end = recipe[i + 6..].find(|c| {
            depth += i32::from(c == '(') - i32::from(c == ')');
            depth == 0
        });
        let call = &recipe[i + 7..i + 6 + end.unwrap()];
        let mut lists = call.splitn(3, ']');
        let mut next = || lists.next().unwrap_or_default();
        let (first, untrusted, options) = (next(), next(), next());
        let (first, trusted) = first.split_once('[').unwrap_or_default();
        let first = words(first);
        cases.push(Case {
            certificate: first.first().cloned().unwrap_or_default(),
            purpose: first.get(1).cloned().unwrap_or_default(),
            trusted: words(trusted),
            untrusted: words(untrusted),
            options: words(options),
            is_good,
        });
    }
    cases
}

fn recipe() -> (String, Vec<Case>) {
    let directory = std::env::var("OPENSSL_TESTS").expect("$OPENSSL_TESTS is not set");
    let recipe = std::fs::read_to_string(format!("{directory}/recipes/25-test_verify.t")).unwrap();
    let cases = cases(&recipe);
    (directory, cases)
}

/// The certificates of all files, in DER
fn der(pem: &[u8]) -> Vec<Vec<u8>> {
    let all = CertificateDer::pem_slice_iter(pem);
    all.map(|c| c.unwrap().to_vec()).collect()
}

/// `None` for one that the recipe has only just made, and for one with OpenSSL's additions about whom to trust.
fn read(directory: &str, name: &str) -> Option<Vec<u8>> {
    let pem = std::fs::read(format!("{directory}/certs/{name}.pem")).ok()?;
    let is_trusted = pem.windows(19).any(|w| w == b"TRUSTED CERTIFICATE");
    (!is_trusted).then_some(pem)
}

/// Where ours stays different, and how the case begins
const JUDGED: [(&str, &str); 3] = [
    (
        "The trusted authority is only for clients. The server has sent another certificate for the same one, which is for all and has been \
         signed by the root. OpenSSL stops at the first, BetterTLS wants the second to be found.",
        r#"ee-cert "sslserver" ["root-cert", "cca-cert"] ["ca-cert"]"#,
    ),
    (
        "A critical extension for those who sign answers about revoked certificates. No server has that.",
        r#"ee-cert-ocsp-nocheck "" "#,
    ),
    (
        "Constraints for the URI of a server. We do not have those, and RFC 5280 wants a certificate to be refused then.",
        r#"nc-uri-cert "" "#,
    ),
];

/// Servers with a key for DSA or X25519, which only libcrypto knows. Neither is any good for TLS 1.3.
const WITHOUT_LIBCRYPTO: [&str; 4] = [
    "ee-cert-dsa-sha384 ",
    "ee-cert-dsa-sha512 ",
    r#"ee-ed25519 "" ["root-ed25519"]"#,
    r#"ee-ed25519 "" ["ee-ed25519"] [] ["-partial_chain"]"#,
];

#[test]
#[ignore = "needs $OPENSSL_TESTS and $LIBCRYPTO"]
fn verify_of_openssl() {
    let (directory, cases) = recipe();
    let (mut others, mut servers, mut more) = (0, 0, 0);
    let mut unexpected = Vec::new();
    for c in &cases {
        let mut now = now_seconds();
        let mut partial_chain = false;
        let mut options = c.options.iter();
        let mut knows = !c.certificate.is_empty();
        while let Some(o) = options.next() {
            match &o[..] {
                "-partial_chain" => partial_chain = true,
                "-attime" => now = options.next().unwrap().parse().unwrap(),
                _ => knows = false,
            }
        }
        let all = |names: &[String]| {
            let files: Option<Vec<_>> = names.iter().map(|n| read(&directory, n)).collect();
            files.map(|f| f.concat())
        };
        let end = [c.certificate.clone()];
        let (Some(end), Some(untrusted), Some(trusted), true) =
            (all(&end), all(&c.untrusted), all(&c.trusted), knows)
        else {
            others += 1;
            continue;
        };
        let chain: Vec<_> = der(&end)
            .into_iter()
            .take(1)
            .chain(der(&untrusted))
            .collect();
        let rules = Rules {
            partial_chain,
            common_name: false,
        };
        let reference = references::openssl(&der(&trusted), &chain, now, None, rules);

        let trust = TrustStore::from_pem(&trusted).unwrap_or(TrustStore::empty());
        let read: Option<Vec<_>> = chain.iter().map(|c| Certificate::from_der(c)).collect();
        let ours = read.map(|chain| {
            if partial_chain {
                trust.verify(&chain, Some(OID_SERVER_AUTH), now, &algorithms())
            } else {
                trust.verify_to_root(&chain, OID_SERVER_AUTH, now, &algorithms())
            }
        });
        let is_ours_good = matches!(ours, Some(Ok(())));
        let what = format!(
            "{} {:?} {:?} {:?} {:?}: {} {reference} {ours:?}",
            c.certificate, c.purpose, c.trusted, c.untrusted, c.options, c.is_good
        );
        if c.purpose == "sslserver" {
            servers += 1;
            if is_ours_good != c.is_good || (reference == 0) != c.is_good {
                unexpected.push(what);
            }
        } else {
            // The certificates are judged as those of servers, by the library. An older one does not have all rules of the recipe.
            more += 1;
            let is_as_written = c.purpose.is_empty() && is_ours_good == c.is_good;
            if is_ours_good != (reference == 0) && !is_as_written {
                unexpected.push(what);
            }
        }
    }
    println!(
        "{} cases, {others} others, {servers} servers, {more} more",
        cases.len()
    );
    let mut known: Vec<_> = JUDGED.iter().map(|(_, start)| *start).collect();
    if cfg!(crypto_in_rust) {
        known.extend(WITHOUT_LIBCRYPTO);
    }
    let judged = |what: &String| known.iter().any(|start| what.starts_with(start));
    let (judged, unexpected): (Vec<_>, Vec<_>) = unexpected.into_iter().partition(judged);
    assert!(unexpected.is_empty(), "{unexpected:#?}");
    // OpenSSL 3 does not know two of them either.
    assert!(judged.len() >= JUDGED.len(), "{judged:#?}");
    assert_eq!([cases.len(), others, servers, more], [205, 85, 28, 92]);
}

/// The way to libcrypto that all programs take by default, with the settings of the recipe instead of theirs
#[cfg(not(crypto_in_rust))]
#[test]
#[ignore = "needs $OPENSSL_TESTS and $LIBCRYPTO"]
fn verify_of_openssl_with_libcrypto() {
    use sd_shared::crypto_util::X509;
    use sd_shared::crypto_util::chain::{Settings, Store};

    let (directory, cases) = recipe();
    let mut others = 0;
    let mut tried = std::collections::BTreeMap::<&str, usize>::new();
    let mut unexpected = Vec::new();
    for c in &cases {
        let defaults = match &c.purpose[..] {
            "" => Some(None),
            "sslserver" => Some(Some(c"ssl_server")),
            "sslclient" => Some(Some(c"ssl_client")),
            _ => None,
        };
        let mut s = Settings {
            defaults: defaults.flatten(),
            security_level: 1,
            depth: None,
            partial_chain: false,
            common_name: false,
            now: now_seconds(),
        };
        let mut knows = defaults.is_some() && !c.certificate.is_empty();
        let mut options = c.options.iter();
        while let Some(o) = options.next() {
            match &o[..] {
                "-partial_chain" => s.partial_chain = true,
                "-attime" => s.now = options.next().unwrap().parse().unwrap(),
                "-auth_level" => s.security_level = options.next().unwrap().parse().unwrap(),
                "-verify_depth" => s.depth = Some(options.next().unwrap().parse().unwrap()),
                _ => knows = false,
            }
        }
        let end = read(&directory, &c.certificate);
        let untrusted: Option<Vec<_>> = c.untrusted.iter().map(|n| read(&directory, n)).collect();
        // Here also those with OpenSSL's additions
        let trusted = c.trusted.iter();
        let trusted: Result<Vec<_>, _> = trusted
            .map(|n| std::fs::read(format!("{directory}/certs/{n}.pem")))
            .collect();
        let (Some(end), Some(untrusted), Ok(trusted), true) = (end, untrusted, trusted, knows)
        else {
            others += 1;
            continue;
        };
        let mut store = Store::new().unwrap();
        store.add_pem(&trusted.concat(), true).unwrap();
        let chain: Vec<_> = der(&end)
            .into_iter()
            .take(1)
            .chain(der(&untrusted.concat()))
            .map(|c| X509::from_peer(&c).unwrap())
            .collect();
        let verdict = store.verify(&chain.iter().collect::<Vec<_>>(), &s);
        *tried.entry(&c.purpose).or_default() += 1;
        if verdict.is_ok() != c.is_good {
            unexpected.push(format!(
                "{} {:?} {:?} {:?} {:?}: {} {verdict:?}",
                c.certificate, c.purpose, c.trusted, c.untrusted, c.options, c.is_good
            ));
        }
    }
    println!("{} cases, {others} others, {tried:?}", cases.len());
    // The recipe is that of OpenSSL 4.1, and `openssl verify` of 3.5 fails here as well.
    let is_old = std::env::var("LIBCRYPTO").is_ok_and(|l| l.ends_with(".so.3"));
    let known: &[&str] = if is_old {
        &[
            "ee-cert-dsa-sha384 ",
            "ee-cert-dsa-sha512 ",
            "badcn1-cert ",
            "badalt6-cert ",
            "badalt7-cert ",
            "ee-expired2 ",
        ]
    } else {
        &[]
    };
    unexpected.retain(|what| !known.iter().any(|k| what.starts_with(k)));
    assert!(unexpected.is_empty(), "{unexpected:#?}");
    assert_eq!([cases.len(), others], [205, 35]);
    assert_eq!(
        Vec::from_iter(tried),
        [("", 84), ("sslclient", 6), ("sslserver", 80)]
    );
}
