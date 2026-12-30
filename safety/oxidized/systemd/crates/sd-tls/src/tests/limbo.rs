//! x509-limbo, which has the name constraints and the paths of BetterTLS as well: `$LIMBO` is its `limbo.json`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use sd_basic::json::Value;

use crate::client::{Peer, Verify};
use crate::provider::algorithms;
use crate::references::{self, Name, Rules};
use crate::tls::{VerifyServer, certificate_error};
use crate::x509;
use crate::x509::rust::{Certificate, OID_SERVER_AUTH, TrustStore};

/// For cases that do not have a time. Their certificates are valid from 1970 to 2969.
const NOW: i64 = 1_798_600_000;

fn strings<'a>(case: &'a Value, name: &str) -> Vec<&'a str> {
    let list = case[name].as_array().unwrap();
    list.iter().map(|v| v.as_str().unwrap()).collect()
}

fn der(pem: &str) -> Vec<u8> {
    CertificateDer::from_pem_slice(pem.as_bytes())
        .unwrap()
        .to_vec()
}

struct Case<'a> {
    id: &'a str,
    /// In PEM, as a file of them has it
    trust: String,
    trusted: Vec<Vec<u8>>,
    chain: Vec<Vec<u8>>,
    now: i64,
    name: Option<Name<'a>>,
    is_good: bool,
    is_client: bool,
    features: Vec<&'a str>,
}

impl<'a> Case<'a> {
    fn new(case: &'a Value) -> Self {
        let trusted = strings(case, "trusted_certs");
        let peer = case["peer_certificate"].as_str().unwrap();
        let others = strings(case, "untrusted_intermediates");
        let time = case["validation_time"].as_str();
        let name = &case["expected_peer_name"];
        Self {
            id: case["id"].as_str().unwrap(),
            trust: trusted.join("\n"),
            trusted: trusted.iter().map(|c| der(c)).collect(),
            chain: std::iter::once(peer).chain(others).map(der).collect(),
            now: time.map_or(NOW, |t| {
                let t = t
                    .replace("+00:00", "Z")
                    .replace('T', " ")
                    .replace('Z', " UTC");
                (sd_basic::time::parse_timestamp(&t).unwrap() / 1_000_000) as i64
            }),
            name: name["value"].as_str().map(|v| match name["kind"].as_str() {
                Some("IP") => Name::Address(v.parse().unwrap()),
                _ => Name::Host(v),
            }),
            is_good: case["expected_result"].as_str() == Some("SUCCESS"),
            is_client: case["validation_kind"].as_str() == Some("CLIENT"),
            features: strings(case, "features"),
        }
    }

    /// Without a name there is only the chain.
    fn chain_only(&self) -> Result<(), String> {
        let trust = TrustStore::from_pem(self.trust.as_bytes()).unwrap_or(TrustStore::empty());
        let read = |c: &Vec<u8>| Certificate::from_der(c);
        let chain: Option<Vec<_>> = self.chain.iter().map(read).collect();
        let chain = chain.ok_or("malformed")?;
        let r = trust.verify_to_root(&chain, OID_SERVER_AUTH, self.now, &algorithms());
        r.map_err(|e| e.openssl_status().0.to_owned())
    }

    /// By the client of resolved, without an error if it accepts the server.
    fn resolved(&self) -> Result<(), String> {
        let peer = match self.name {
            Some(Name::Host(h)) => Peer::Host(h.into()),
            Some(Name::Address(a)) => Peer::Address(a),
            None => return self.chain_only(),
        };
        let trust = TrustStore::from_pem(self.trust.as_bytes()).unwrap_or(TrustStore::empty());
        let verify = Verify {
            trust: Arc::new(trust),
            peer: Some(peer),
        };
        let chain = self.certificates();
        let r = verify.verify_at(self.now, &chain[0], &chain[1..]);
        r.map(drop).map_err(|e| certificate_error(&e).unwrap())
    }

    fn certificates(&self) -> Vec<CertificateDer<'_>> {
        self.chain
            .iter()
            .map(|c| CertificateDer::from(&c[..]))
            .collect()
    }

    fn host(&self) -> Option<String> {
        self.name.map(|n| match n {
            Name::Host(h) => h.into(),
            Name::Address(a) => a.to_string(),
        })
    }

    /// By libcrypto, with nothing of ours in between
    fn openssl(&self, partial_chain: bool, common_name: bool) -> i32 {
        let rules = Rules {
            partial_chain,
            common_name,
        };
        references::openssl(&self.trusted, &self.chain, self.now, self.name, rules)
    }

    /// By the clients that upload journals, download, and so on. `None` for a case without a name, since they always have one.
    fn client(&self) -> Option<Result<(), String>> {
        let trust = x509::TrustStore::from_pem(self.trust.as_bytes());
        let verify = VerifyServer {
            trust: Some(trust.unwrap_or(x509::TrustStore::empty())),
            host: self.host()?,
        };
        let chain = self.certificates();
        let r = verify.verify_at(self.now, &chain[0], &chain[1..]);
        Some(r.map(drop).map_err(|e| certificate_error(&e).unwrap()))
    }
}

/// What such a client says, and a server, if this module of [`x509`] judges
macro_rules! judge {
    ($name:ident, $module:ident) => {
        mod $name {
            use super::Case;
            use crate::x509::$module::{TrustStore, read_chain};

            pub fn curl(c: &Case<'_>) -> Result<(), String> {
                let trust = TrustStore::from_pem(c.trust.as_bytes());
                let chain = read_chain(&c.certificates());
                let r = trust
                    .unwrap_or(TrustStore::empty())
                    .verify_server(&chain, c.now);
                r.map_err(|e| {
                    let (text, code) = e.openssl_status();
                    format!("SSL certificate OpenSSL verify result: {text} ({code})")
                })?;
                c.host().map_or(Ok(()), |h| chain[0].verify_host(&h))
            }

            /// Servers look at the certificates of clients, but not at the names in them.
            pub fn server(c: &Case<'_>) -> Result<(), String> {
                let trust = TrustStore::for_clients(c.trust.as_bytes());
                let trust = trust.ok_or("nothing is trusted")?;
                let r = trust.verify_client(&read_chain(&c.certificates()), c.now);
                r.map_err(|e| e.gnutls_status().to_owned())
            }
        }
    };
}
judge!(ours, rust);
#[cfg(not(crypto_in_rust))]
judge!(libcrypto, library);

/// Optional parts of limbo that ours does not have either: lists of revoked certificates, which no program of systemd reads, and a limit for
/// the length of a chain that the caller chooses.
const NOT_APPLICABLE: [&str; 2] = ["has-crl", "max-chain-depth"];

type Judged = &'static [(&'static str, &'static [&'static str])];

/// What limbo refuses and ours accepts, and why it stays that way. OpenSSL accepts all of them as well.
const ACCEPTED: Judged = &[
    (
        "It is forbidden to make such a certificate. RFC 5280 does not tell whoever checks one to look for that, and it changes nothing.",
        &[
            "rfc5280::aki::intermediate-missing-aki",
            "rfc5280::aki::leaf-missing-aki",
            "rfc5280::leaf-ku-keycertsign",
            "rfc5280::nc::permitted-dns-match-noncritical",
            "rfc5280::pc::ica-noncritical-pc",
            "rfc5280::root-missing-basic-constraints",
            "rfc5280::root-non-critical-basic-constraints",
            "rfc5280::san::noncritical-with-empty-subject",
            "rfc5280::serial::too-long",
            "rfc5280::serial::zero",
            "rfc5280::ski::intermediate-missing-ski",
            "rfc5280::ski::root-missing-ski",
        ],
    ),
    (
        "Many have such a constraint. It counts as in OpenSSL: for what is below that name, and not for the name.",
        &["rfc5280::nc::invalid-dnsname-leading-period"],
    ),
    (
        "Many hosts have such a name.",
        &["rfc5280::san::underscore-dns"],
    ),
    (
        "These rules are for the authorities that browsers trust. systemd also talks to servers with a certificate of a company or a person.",
        &[
            "webpki::aki::root-with-aki-missing-keyidentifier",
            "webpki::cn::case-mismatch",
            "webpki::cn::ipv4-hex-mismatch",
            "webpki::cn::ipv4-leading-zeros-mismatch",
            "webpki::cn::ipv6-non-rfc5952-mismatch",
            "webpki::cn::ipv6-uncompressed-mismatch",
            "webpki::cn::ipv6-uppercase-mismatch",
            "webpki::cn::not-in-san",
            "webpki::cn::punycode-not-in-san",
            "webpki::cn::utf8-vs-punycode-mismatch",
            "webpki::ee-basicconstraints-ca",
            "webpki::eku::ee-anyeku",
            "webpki::eku::ee-critical-eku",
            "webpki::eku::ee-without-eku",
            "webpki::eku::root-has-eku",
            "webpki::forbidden-rsa-key-not-divisible-by-8-in-leaf",
            "webpki::forbidden-rsa-not-divisible-by-8-in-root",
            "webpki::malformed-aia",
            "webpki::san::public-suffix-multi-label-wildcard-san",
            "webpki::san::san-critical-with-nonempty-subject",
        ],
    ),
];

/// Only libcrypto knows these algorithms. DSA has 2048 bits here.
const ACCEPTED_BY_LIBCRYPTO: &[&str] = &[
    "rfc9881::ml-dsa-44-key-agreement",
    "rfc9881::ml-dsa-44-key-encipherment",
    "webpki::forbidden-dsa-leaf",
    "webpki::forbidden-dsa-root",
];

/// Only by the clients that follow curl
const ACCEPTED_BY_CURL: Judged = &[
    (
        "Without any other name the common name counts. The manual of systemd-journal-upload makes certificates like that.",
        &["webpki::san::no-san", "webpki::v1-cert"],
    ),
    (
        "Every certificate that is trusted is the end, whatever it says about its issuer.",
        &[
            "rfc5280::aki::cross-signed-root-missing-aki",
            "webpki::aki::root-with-aki-all-fields",
            "webpki::aki::root-with-aki-authoritycertissuer",
            "webpki::aki::root-with-aki-authoritycertserialnumber",
            "webpki::aki::root-with-aki-ski-mismatch",
        ],
    ),
];

/// What limbo accepts and ours refuses, as OpenSSL does: the key of a server is one that may only sign certificates.
const REFUSED: &[&str] = &[
    "pathlen::validation-ignores-pathlen-in-leaf",
    "rfc5280::ca-as-leaf",
];

/// Likewise, by the rules that OpenSSL has if nobody asks for others: a trusted certificate has to sign itself.
const REFUSED_BY_RESOLVED: &[&str] = &[
    "cve::cve-2024-0567",
    "rfc5280::root-and-intermediate-swapped",
];

/// The authorities on the only path are for mail. GnuTLS does not find the path, and never asks a client for the purpose, as we do not.
const ACCEPTED_BY_SERVER: &[&str] = &[
    "bettertls::pathbuilding::tc44",
    "bettertls::pathbuilding::tc71",
    "bettertls::pathbuilding::tc77",
];

const REFUSED_WITHOUT_LIBCRYPTO: &[&str] = &[
    "rfc9881::ml-dsa-44",
    "rfc9881::ml-dsa-65",
    "rfc9881::ml-dsa-87",
];

fn ids(judged: Judged) -> impl Iterator<Item = &'static str> {
    judged.iter().flat_map(|(_, ids)| *ids).copied()
}

/// The cases that ours judges in another way than limbo, for a client by the rules of curl or of resolved
fn exceptions(curl: bool) -> BTreeSet<&'static str> {
    let mut all: BTreeSet<_> = ids(ACCEPTED).chain(REFUSED.iter().copied()).collect();
    if curl {
        all.extend(ids(ACCEPTED_BY_CURL));
    } else {
        all.extend(REFUSED_BY_RESOLVED);
    }
    all.extend(if cfg!(crypto_in_rust) {
        REFUSED_WITHOUT_LIBCRYPTO
    } else {
        ACCEPTED_BY_LIBCRYPTO
    });
    all
}

#[test]
#[ignore = "needs $LIMBO, $LIBCRYPTO and $LIBGNUTLS"]
fn limbo() {
    let path = std::env::var("LIMBO").expect("$LIMBO is not set");
    let text = std::fs::read_to_string(path).unwrap();
    let all: Value = text.parse().unwrap();
    let all = all["testcases"].as_array().unwrap();
    let mut n = BTreeMap::<&str, usize>::new();
    let mut count = |what, yes| *n.entry(what).or_default() += usize::from(yes);
    let (mut unexpected, mut found) = (Vec::new(), [BTreeSet::new(), BTreeSet::new()]);
    for case in all {
        let c = Case::new(case);
        count("cases", true);
        if c.features.iter().any(|f| NOT_APPLICABLE.contains(f)) {
            count("not applicable", true);
            continue;
        }
        let gnutls = references::gnutls(c.trust.as_bytes(), &c.chain, c.now);
        let server = ours::server(&c);
        let is_only_ours = server.is_ok() && gnutls != 0;
        count("chains that only GnuTLS refuses", is_only_ours);
        count(
            "chains that only our server refuses",
            server.is_err() && gnutls == 0,
        );
        if is_only_ours && !c.is_good && !ACCEPTED_BY_SERVER.contains(&c.id) {
            unexpected.push(format!("server {}: GnuTLS says {gnutls:#x}", c.id));
        }
        if c.is_client {
            count("clients", true);
            count("clients, right", server.is_ok() == c.is_good);
            count("clients, GnuTLS right", (gnutls == 0) == c.is_good);
            if server.is_ok() != c.is_good {
                unexpected.push(format!("server {}: {server:?}", c.id));
            }
            continue;
        }
        count("servers", true);
        let resolved = c.resolved();
        for (curl, ours) in [(false, &resolved), (true, &ours::curl(&c))] {
            let reference = c.openssl(curl, false);
            let [right, reference_right] = if curl {
                [
                    "servers, right with curl",
                    "servers, OpenSSL right with a partial chain",
                ]
            } else {
                ["servers, right with resolved", "servers, OpenSSL right"]
            };
            count(right, ours.is_ok() == c.is_good);
            count(reference_right, (reference == 0) == c.is_good);
            if ours.is_ok() == c.is_good {
                continue;
            }
            // By the common name, as above
            let has_no_name = resolved.as_ref().is_err_and(|e| e.ends_with("mismatch"));
            if curl && has_no_name && c.id.starts_with("bettertls::nameconstraints") {
                count("servers of BetterTLS without a name", true);
            } else if exceptions(curl).contains(c.id) {
                found[usize::from(curl)].insert(c.id);
            } else {
                unexpected.push(format!(
                    "{right} {}: {ours:?}, OpenSSL says {reference}",
                    c.id
                ));
            }
        }
    }
    for (what, n) in &n {
        println!("{n:6} {what}");
    }
    assert!(unexpected.is_empty(), "{unexpected:#?}");
    for curl in [false, true] {
        assert_eq!(found[usize::from(curl)], exceptions(curl));
    }
    let numbers = [
        "cases",
        "not applicable",
        "clients, right",
        "servers, right with resolved",
        "servers, right with curl",
    ]
    .map(|w| n[w]);
    let expected = if cfg!(crypto_in_rust) {
        [9810, 27, 10, 9732, 9655]
    } else {
        [9810, 27, 10, 9731, 9654]
    };
    assert_eq!(numbers, expected);
}

/// How libcrypto judges clients, where GnuTLS says something else: they are accepted here. All but two of them are good for limbo as well.
#[cfg(not(crypto_in_rust))]
const MORE_THAN_GNUTLS: &[&str] = &[
    // It does not try another path if there is one with something wrong in it.
    "bettertls::pathbuilding::tc48",
    "bettertls::pathbuilding::tc49",
    "bettertls::pathbuilding::tc51",
    "bettertls::pathbuilding::tc55",
    "bettertls::pathbuilding::tc57",
    // It counts authorities that have issued themselves.
    "pathlen::self-issued-certs-pathlen",
    // Constraints for kinds of names that it does not have
    "rfc5280::nc::nc-forbids-othername-noop",
    "rfc5280::nc::permitted-dn-match",
    // Nor does it have this algorithm.
    "rfc9881::ml-dsa-44",
    "rfc9881::ml-dsa-44-key-agreement",
    "rfc9881::ml-dsa-44-key-encipherment",
    "rfc9881::ml-dsa-65",
    "rfc9881::ml-dsa-87",
];

/// Likewise, and they are refused here.
#[cfg(not(crypto_in_rust))]
const LESS_THAN_GNUTLS: &[&str] = &[
    // More than 2^20 comparisons of names
    "pathological::nc-dos-3",
    // Extensions that it knows, and that must not be critical
    "rfc5280::aki::critical-aki",
    "rfc5280::ee-critical-aia-invalid",
    // An address of the wrong size, which it ignores
    "bettertls::nameconstraints::tc8866",
    // It has constraints for the last certificate only, and not for the authorities in between.
    "rfc5280::nc::intermediate-with-own-nc-rejected-by-issuer-nc",
    "rfc5280::nc::intermediate-with-san-rejected-by-intermediate-nc",
    "rfc5280::nc::intermediate-with-san-rejected-by-root-nc",
    "rfc5280::nc::nc-forbids-same-chain-ica",
];

/// In OpenSSL 3 a certificate has expired in the last second in which it is valid.
#[cfg(not(crypto_in_rust))]
const LESS_THAN_GNUTLS_BY_OPENSSL_3: &[&str] = &[
    "rfc5280::validity::notafter-exact",
    "rfc5280::validity::notafter-fractional",
];

/// With libcrypto as the judge there is nothing to choose: it says what [`references::openssl()`] says, which has nothing of ours in between.
#[cfg(not(crypto_in_rust))]
#[test]
#[ignore = "needs $LIMBO, $LIBCRYPTO and $LIBGNUTLS"]
fn limbo_with_libcrypto() {
    let path = std::env::var("LIMBO").expect("$LIMBO is not set");
    let text = std::fs::read_to_string(path).unwrap();
    let all: Value = text.parse().unwrap();
    let is_old = std::env::var("LIBCRYPTO").is_ok_and(|l| l.ends_with(".so.3"));
    let [mut clients, mut servers, mut right, mut reference_right] = [0; 4];
    let [mut by_common_name, mut not_by_common_name] = [0; 2];
    let (mut more, mut less) = (BTreeSet::new(), BTreeSet::new());
    let mut unexpected = Vec::new();
    for case in all["testcases"].as_array().unwrap() {
        let c = Case::new(case);
        if c.features.iter().any(|f| NOT_APPLICABLE.contains(f)) {
            continue;
        }
        let gnutls = references::gnutls(c.trust.as_bytes(), &c.chain, c.now);
        let server = libcrypto::server(&c);
        match (server.is_ok(), gnutls == 0) {
            (true, false) => more.insert(c.id),
            (false, true) => less.insert(c.id),
            _ => false,
        };
        if c.is_client {
            clients += 1;
            continue;
        }
        servers += 1;
        let curl = libcrypto::curl(&c);
        if let Some(client) = c.client() {
            assert_eq!(client, curl, "{}", c.id);
        }
        let reference = c.openssl(true, false);
        right += usize::from(curl.is_ok() == c.is_good);
        reference_right += usize::from((reference == 0) == c.is_good);
        let agrees = match (&curl, reference) {
            (Ok(()), 0) => true,
            // curl takes the common name if there is no other, which OpenSSL 4 only does on demand.
            (Ok(()), 62) => {
                by_common_name += 1;
                c.openssl(true, true) == 0
            }
            (Ok(()), _) => false,
            // OpenSSL 3 even takes it if there is an address, which curl does not.
            (Err(e), 0) => {
                not_by_common_name += 1;
                is_old && e.starts_with("SSL: no alternative certificate subject name matches")
            }
            // There may be something wrong with the chain as well.
            (Err(_), 62 | 64) => true,
            (Err(e), -1) => e.ends_with("(1)"),
            (Err(e), n) => e.ends_with(&format!("({n})")),
        };
        if !agrees {
            unexpected.push(format!("{} {curl:?}, OpenSSL says {reference}", c.id));
        }
    }
    println!("{clients} clients, {servers} servers, {right} right, {reference_right} by OpenSSL");
    assert!(unexpected.is_empty(), "{unexpected:#?}");
    let mut known: BTreeSet<_> = LESS_THAN_GNUTLS.iter().copied().collect();
    if is_old {
        known.extend(LESS_THAN_GNUTLS_BY_OPENSSL_3);
    }
    assert_eq!(more, MORE_THAN_GNUTLS.iter().copied().collect());
    assert_eq!(less, known);
    let numbers = [servers, right, reference_right];
    let (expected, names) = if is_old {
        ([9773, 9561, 9529], [0, 32])
    } else {
        ([9773, 9651, 9689], [38, 0])
    };
    assert_eq!(numbers, expected);
    assert_eq!([by_common_name, not_by_common_name], names);
}
