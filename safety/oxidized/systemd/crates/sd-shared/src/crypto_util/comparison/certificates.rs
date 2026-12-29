use sd_basic::hexdecoct::hexmem;

use super::keys::Compared;
use super::*;

/// What both know of a certificate
type Facts = (Vec<u8>, String, [u8; 32], Option<String>);

fn by_library(der: &[u8]) -> Result<Facts> {
    let c = library::x509_from_der(der)?;
    let key = library::x509_get_pubkey(&c)
        .ok()
        .map(|k| library::openssl_pubkey_to_pem(&k).unwrap());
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
        .map(|k| rust::openssl_pubkey_to_pem(&k).unwrap());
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

fn openssl(args: &[&str], input: &[u8]) -> Vec<u8> {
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
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "openssl {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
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
