use sd_basic::hexdecoct::{hexmem, unbase64mem, unhexmem};

use super::keys::Compared;
use super::*;

/// What both know of a certificate
type Facts = (Vec<u8>, String, [u8; 32], Option<String>);

fn by_library(der: &[u8]) -> Result<Facts> {
    let c = library::x509_from_der(der)?;
    let key = library::x509_get_pubkey(&c)
        .ok()
        .and_then(|k| library::openssl_pubkey_to_pem(&k).ok());
    Ok((
        library::x509_to_der(&c, LOG_DEBUG)?,
        library::x509_get_subject_oneline(&c)?,
        library::x509_fingerprint(&c)?,
        key,
    ))
}

fn by_rust(der: &[u8]) -> Result<Facts> {
    let c = rust::x509_from_der(der)?;
    let key = rust::x509_get_pubkey(&c)
        .ok()
        .and_then(|k| rust::openssl_pubkey_to_pem(&k).ok());
    Ok((
        rust::x509_to_der(&c, LOG_DEBUG)?,
        rust::x509_get_subject_oneline(&c)?,
        rust::x509_fingerprint(&c)?,
        key,
    ))
}

#[test]
#[ignore = "needs $CERTIFICATES and libcrypto"]
fn certificates() {
    need_library();
    let mut random = Random::new();
    let mut compared = Compared::default();
    let (mut whole, mut without_key) = (0, std::collections::BTreeMap::<String, usize>::new());
    let mut subjects = std::collections::BTreeMap::<String, String>::new();
    for (path, _, original) in pem_blocks(&corpus(), "CERTIFICATE") {
        for i in 0..rounds(20) {
            let der = if i == 0 {
                original.clone()
            } else {
                random.damage(&original)
            };
            let (l, mut r) = (by_library(&der), by_rust(&der));
            if let (Ok(l), Ok(r)) = (&l, &mut r) {
                whole += usize::from(i == 0);
                // Keys of kinds that we do not have
                if l.3.is_some() && r.3.is_none() {
                    if i == 0 {
                        *without_key.entry(path.clone()).or_default() += 1;
                    }
                    r.3 = l.3.clone();
                }
                if l.1 != r.1 {
                    subjects.insert(l.1.clone(), std::mem::replace(&mut r.1, l.1.clone()));
                }
            }
            compared.add(&l, &r, &path, &original, &der);
        }
    }
    compared.print("certificates");
    println!("  {whole} of them whole");
    for path in without_key.keys() {
        println!("  a key that we do not have: {path}");
    }
    for (l, r) in subjects {
        println!("  subject\n    {l}\n    {r}");
    }
}

pub(super) fn openssl(args: &[&str], input: &[u8]) -> Vec<u8> {
    let out = run_openssl(args, input);
    let message = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "openssl {args:?}: {message}");
    out.stdout
}

fn run_openssl(args: &[&str], input: &[u8]) -> std::process::Output {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("openssl")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("openssl has to be in $PATH");
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

/// `None` if it does not want to.
fn try_openssl(args: &[&str], input: &[u8]) -> Option<Vec<u8>> {
    let out = run_openssl(args, input);
    out.status.success().then_some(out.stdout)
}

/// Whether a key has signed a certificate: those that openssl makes with each of its algorithms, and those of others.
#[test]
#[ignore = "needs $CERTIFICATES, libcrypto and openssl"]
fn who_has_signed_it() {
    need_library();
    let mut random = Random::new();
    let directory = Signers::new("verify");
    let mut certificates = Vec::new();
    let sizes = ["2048", "1024"].map(|s| format!("rsa_keygen_bits:{s}"));
    let mut kinds = Vec::<Vec<&str>>::new();
    for size in &sizes {
        kinds.push(vec!["RSA", size]);
        kinds.push(vec!["RSA-PSS", size]);
        kinds.push(vec![
            "RSA-PSS",
            size,
            "rsa_pss_keygen_md:sha256",
            "rsa_pss_keygen_mgf1_md:sha256",
        ]);
        kinds.push(vec![
            "RSA-PSS",
            size,
            "rsa_pss_keygen_md:sha512",
            "rsa_pss_keygen_mgf1_md:sha512",
            "rsa_pss_keygen_saltlen:20",
        ]);
        kinds.push(vec![
            "RSA-PSS",
            size,
            "rsa_pss_keygen_md:sha256",
            "rsa_pss_keygen_mgf1_md:sha1",
        ]);
    }
    let curves = [
        "secp224r1",
        "prime256v1",
        "secp384r1",
        "secp521r1",
        "brainpoolP256r1",
        "brainpoolP256t1",
        "brainpoolP384r1",
        "brainpoolP384t1",
    ]
    .map(|c| format!("ec_paramgen_curve:{c}"));
    kinds.extend(curves.iter().map(|c| vec!["EC", c.as_str()]));
    kinds.extend([vec!["ED25519"], vec!["ED448"]]);
    let (mut made, mut not_made) = (0, 0);
    for kind in &kinds {
        let key = directory.path("one", "key");
        let mut args = vec!["genpkey", "-algorithm", kind[0], "-out", &key];
        for option in &kind[1..] {
            args.extend(["-pkeyopt", option]);
        }
        openssl(&args, b"");
        let digests = [
            "sha1",
            "sha224",
            "sha256",
            "sha384",
            "sha512",
            "sha512-224",
            "sha512-256",
            "sha3-224",
            "sha3-256",
            "sha3-384",
            "sha3-512",
            "md5",
        ];
        let paddings: &[&[&str]] = match kind[0] {
            "RSA" => &[
                &[],
                &["rsa_padding_mode:pss"],
                &["rsa_padding_mode:pss", "rsa_pss_saltlen:digest"],
                &["rsa_padding_mode:pss", "rsa_pss_saltlen:7"],
                &["rsa_padding_mode:pss", "rsa_mgf1_md:sha224"],
            ],
            "RSA-PSS" => &[&[], &["rsa_pss_saltlen:32"]],
            _ => &[&[]],
        };
        let digests = if kind[0].starts_with("ED") {
            &digests[..1]
        } else {
            &digests[..]
        };
        for digest in digests {
            for padding in paddings {
                let digest = format!("-{digest}");
                let mut args = vec![
                    "req", "-x509", "-new", "-key", &key, "-subj", "/CN=one", &digest,
                ];
                for option in *padding {
                    args.extend(["-sigopt", option]);
                }
                let Some(pem) = try_openssl(&args, b"") else {
                    not_made += 1;
                    continue;
                };
                made += 1;
                let der = rust::x509_from_der(
                    &sd_crypto::pem::blocks(&pem).next().unwrap().data.unwrap(),
                );
                let der = rust::x509_to_der(&der.unwrap(), LOG_DEBUG).unwrap();
                certificates.push((format!("{kind:?} {digest} {padding:?}"), der));
            }
        }
    }
    println!("{made} certificates made, {not_made} that openssl refuses to make");
    for (path, _, der) in pem_blocks(&corpus(), "CERTIFICATE") {
        certificates.push((path, der));
    }

    let parse = |der: &[u8]| sd_crypto::x509::Certificate::from_der(der);
    let mut by_name = std::collections::BTreeMap::<Vec<u8>, Vec<Vec<u8>>>::new();
    for (_, der) in &certificates {
        if let Ok(c) = parse(der) {
            by_name
                .entry(c.subject().to_vec())
                .or_default()
                .push(der.clone());
        }
    }
    let verify = |der: &[u8], issuer: &[u8]| {
        let l = library::x509_from_der(der).and_then(|c| {
            let key = library::x509_get_pubkey(&library::x509_from_der(issuer)?)?;
            Ok(library::x509_verify(&c, &key))
        });
        let r = rust::x509_from_der(der).and_then(|c| {
            let key = rust::x509_get_pubkey(&rust::x509_from_der(issuer)?)?;
            Ok(rust::x509_verify(&c, &key))
        });
        (l == Ok(true), r == Ok(true))
    };
    let (mut cases, mut good, mut not_known) = (0, 0, 0);
    let mut only_library = std::collections::BTreeMap::<String, usize>::new();
    let mut only_rust = Vec::new();
    for (name, der) in &certificates {
        let Ok(c) = parse(der) else { continue };
        let empty = Vec::new();
        let others = by_name.get(c.issuer()).unwrap_or(&empty);
        for issuer in std::iter::once(der).chain(others.iter().take(5)) {
            for i in 0..rounds(20) {
                let damaged = if i == 0 {
                    der.clone()
                } else {
                    random.damage(der)
                };
                cases += 1;
                match verify(&damaged, issuer) {
                    (true, true) => good += 1,
                    (false, false) => {}
                    (true, false) => {
                        *only_library
                            .entry(format!("{name}, whole: {}", i == 0))
                            .or_default() += 1
                    }
                    // Version 3 makes them with SHA-512/224 and SHA-512/256, and does not know its own then. Version 4 does.
                    (false, true) if i == 0 && name.contains("-sha512-2") => not_known += 1,
                    (false, true) => {
                        only_rust.push(format!("{name} {}", difference(der, &damaged)))
                    }
                }
            }
        }
    }
    println!(
        "{cases} questions who has signed a certificate, {good} right ones, {not_known} not known to the library"
    );
    for (name, n) in only_library {
        println!("  {n:6} only the library: {name}");
    }
    assert!(only_rust.is_empty(), "only we accept {only_rust:#?}");
}

/// `pkcs7_verify_test()` of OpenSSL's `test/pkcs7_test.c`, which has the certificate as an array, and the message in pieces
#[test]
#[ignore = "needs $OPENSSL_TESTS and libcrypto"]
fn pkcs7_verify_test() {
    need_library();
    let directory = std::env::var("OPENSSL_TESTS").expect("$OPENSSL_TESTS is not set");
    let text = std::fs::read_to_string(format!("{directory}/pkcs7_test.c")).unwrap();
    let after = |what: &str| text.split_once(what).unwrap().1;
    let array = after("cert_der[] = {").split_once('}').unwrap().0;
    let hex: String = array
        .split(',')
        .map(|b| b.trim().trim_start_matches("0x"))
        .collect();
    let certificate = unhexmem(&hex).unwrap();
    let pem = sd_crypto::pem::encode("CERTIFICATE", &certificate).to_vec();
    let certificate = [("one".to_owned(), pem)];
    // It begins after the headers of the last part.
    let signature = after(r#"filename=\"smime.p7s\"\n\n","#);
    let signature = signature.split_once("};").unwrap().0;
    let signature: String = signature.split('"').skip(1).step_by(2).collect();
    let signature = signature.split("------").next().unwrap();
    let signature = signature.replace(r"\n", "");
    let signature = unbase64mem(&signature).unwrap();
    for (data, good) in [
        ("Content-Type: text/plain\r\n\r\nhello world", true),
        ("Content-Type: text/plain\r\n\r\nhello World", false),
    ] {
        let l = library::pkcs7_verify_detached(&signature, data.as_bytes(), &certificate);
        let r = rust::pkcs7_verify_detached(&signature, data.as_bytes(), &certificate);
        assert_eq!((l, r), (Ok(good), Ok(good)));
    }
}

/// Keys with certificates in a directory: `NAME.key` and `NAME.crt`
struct Signers(std::path::PathBuf);

impl Signers {
    const NAMES: [(&str, &[&str]); 4] = [
        ("rsa", &["rsa:2048"]),
        ("rsa2", &["rsa:3072"]),
        ("ec", &["ec", "-pkeyopt", "ec_paramgen_curve:P-256"]),
        ("ec384", &["ec", "-pkeyopt", "ec_paramgen_curve:P-384"]),
    ];

    fn new(test: &str) -> Self {
        let d = std::env::temp_dir().join(format!("test-crypto-{test}-{}", std::process::id()));
        std::fs::create_dir(&d).unwrap();
        let s = Self(d);
        for (name, kind) in Self::NAMES {
            let (key, crt, subject) = (
                s.path(name, "key"),
                s.path(name, "crt"),
                format!("/O=Test/CN={name}"),
            );
            let mut args = vec!["req", "-x509", "-nodes", "-newkey"];
            args.extend(kind);
            args.extend([
                "-keyout", &key, "-out", &crt, "-subj", &subject, "-days", "2",
            ]);
            openssl(&args, b"");
        }
        s
    }

    fn path(&self, name: &str, what: &str) -> String {
        self.0.join(format!("{name}.{what}")).display().to_string()
    }

    fn read(&self, name: &str, what: &str) -> Vec<u8> {
        std::fs::read(self.path(name, what)).unwrap()
    }
}

impl Drop for Signers {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What each signs the other has to accept, with the right certificate only.
#[test]
#[ignore = "needs libcrypto and openssl"]
fn pkcs7() {
    need_library();
    let s = Signers::new("pkcs7");
    let mut random = Random::new();
    let mut count = Count::default();
    let certificates: Vec<_> = Signers::NAMES
        .iter()
        .map(|(n, _)| ((*n).to_owned(), s.read(n, "crt")))
        .collect();
    let (mut only_library, mut only_rust) = (0, Vec::new());
    let mut both =
        |signature: &[u8], data: &[u8], certificates: &[(String, Vec<u8>)], what: &str| {
            let l = library::pkcs7_verify_detached(signature, data, certificates);
            let r = rust::pkcs7_verify_detached(signature, data, certificates);
            match (l, r) {
                (Ok(true), Ok(true)) => {}
                (Ok(true), _) => only_library += 1,
                (_, Ok(true)) => only_rust.push(what.to_owned()),
                _ => {}
            }
            count.cases += 1;
            count.succeeded += usize::from(l == Ok(true) && r == Ok(true));
            r
        };
    for (name, _) in Signers::NAMES {
        let path = s.path(name, "crt");
        let source = crate::crypto_util::CertificateSource::default();
        let (lc, rc) = (
            library::openssl_load_x509_certificate(&source, &path).unwrap(),
            rust::openssl_load_x509_certificate(&source, &path).unwrap(),
        );
        let lk = library::Pkey::from_pem(&s.read(name, "key"))
            .unwrap()
            .unwrap();
        let rk = to_rust(&lk);
        for _ in 0..rounds(40) {
            let data = random.up_to(200);
            let l = library::pkcs7_sign_detached(&lc, &lk, &data, LOG_DEBUG).unwrap();
            let r = rust::pkcs7_sign_detached(&rc, &rk, &data, LOG_DEBUG).unwrap();
            if name.starts_with("rsa") {
                assert_eq!(hexmem(&l), hexmem(&r), "{name}");
            } else {
                // All but the signature itself, which has a random number in it, and the lengths that depend on it.
                let der = rust::x509_to_der(&rc, LOG_DEBUG).unwrap();
                let end =
                    |s: &[u8]| s.windows(der.len()).position(|w| w == der).unwrap() + der.len();
                assert_eq!(hexmem(&l[23..end(&l)]), hexmem(&r[23..end(&r)]), "{name}");
            }
            for signature in [&l, &r] {
                assert_eq!(both(signature, &data, &certificates, name), Ok(true));
                let others: Vec<_> = certificates
                    .iter()
                    .filter(|(n, _)| n != name)
                    .cloned()
                    .collect();
                assert_eq!(both(signature, &data, &others, name), Ok(false));
                assert_eq!(
                    both(signature, &random.damage(&data), &certificates, name),
                    Ok(false)
                );
                for _ in 0..10 {
                    let damaged = random.damage(signature);
                    let _ = both(
                        &damaged,
                        &data,
                        &certificates,
                        &format!("{name} {}", difference(signature, &damaged)),
                    );
                }
            }
        }
        // A certificate for another key
        let other = if name == "rsa" { "rsa2" } else { "rsa" };
        let ok = to_rust(
            &library::Pkey::from_pem(&s.read(other, "key"))
                .unwrap()
                .unwrap(),
        );
        assert!(rust::pkcs7_sign_detached(&rc, &ok, b"x", LOG_DEBUG).is_err());
    }

    // What the program makes, with other digests, attributes, several signers, and the data in it
    for options in [
        &["-noattr"][..],
        &["-nocerts"],
        &["-md", "sha384"],
        &["-md", "sha512", "-noattr"],
        &["-md", "sha1"],
        &["-md", "sha3-256", "-noattr"],
        &["-nosmimecap"],
        &["-signer", "@ec", "-inkey", "#ec"],
        &[
            "-signer", "@ec384", "-inkey", "#ec384", "-md", "sha384", "-noattr",
        ],
        &["-nodetach"],
        &["-nodetach", "-noattr"],
        &["-stream"],
    ] {
        for (name, _) in Signers::NAMES {
            let options: Vec<_> = options
                .iter()
                .map(|o| match o.split_at(1) {
                    ("@", n) => s.path(n, "crt"),
                    ("#", n) => s.path(n, "key"),
                    _ => (*o).to_owned(),
                })
                .collect();
            let (crt, key) = (s.path(name, "crt"), s.path(name, "key"));
            let mut args = vec![
                "smime", "-sign", "-binary", "-outform", "der", "-signer", &crt, "-inkey", &key,
            ];
            args.extend(options.iter().map(|o| &o[..]));
            let data = random.up_to(200);
            let signature = openssl(&args, &data);
            let what = format!("{name} {options:?}");
            let r = both(&signature, &data, &certificates, &what);
            println!("  {what}: {r:?}");
            for _ in 0..rounds(40) {
                let damaged = random.damage(&signature);
                let _ = both(
                    &damaged,
                    &data,
                    &certificates,
                    &format!("{what} {}", difference(&signature, &damaged)),
                );
            }
            assert_ne!(
                both(&signature, b"something else", &certificates, &what),
                Ok(true)
            );
        }
    }
    println!(
        "PKCS#7: {} cases, {} succeed in both",
        count.cases, count.succeeded
    );
    // Algorithms without a meaning, and damaged certificates that the library does not mind
    println!("  {} that only the library accepts", only_library);
    assert!(
        only_rust.is_empty(),
        "we accept more than the library: {only_rust:#?}"
    );
}

fn to_rust(key: &library::Pkey) -> rust::Pkey {
    super::keys::to_rust(key)
}
