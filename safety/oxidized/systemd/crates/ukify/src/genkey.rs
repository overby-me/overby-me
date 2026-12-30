//! Makes keys and certificates, for whoever has none.

use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::ptr::{null, null_mut};

use sd_basic::hexdecoct::{base64mem_full, unbase64mem};
use sd_basic::hostname_setup::gethostname_malloc;
use sd_basic::json::Map;
use sd_basic::memory_util::Erased;
use sd_basic::random_util::random_bytes;
use sd_basic::time::{USEC_PER_SEC, localtime_or_gmtime_usec, now};
use sd_shared::crypto_util::{Pkey, digest_and_sign, openssl_pubkey_to_pem};
use sd_shared::pkcs7::der::{self, oid, tlv};

use crate::error::{Error, Result};
use crate::measure::key_groups;
use crate::options::{Namespace, Source};
use crate::python::{self, repr};

/// In bytes, <https://datatracker.ietf.org/doc/html/rfc5280>
const COMMON_NAME_MAX_LEN: usize = 64;

/// What Microsoft has as supported for Secure Boot
const KEY_BITS: u16 = 2048;

const DAY: i64 = 24 * 60 * 60;

const BOOLEAN: u8 = 0x01;
const UTF8_STRING: u8 = 0x0c;
const OID_COMMON_NAME: &str = "2.5.4.3";
const OID_BASIC_CONSTRAINTS: &str = "2.5.29.19";
const OID_SHA256_WITH_RSA: &str = "1.2.840.113549.1.1.11";

fn crypto_error(e: nix::errno::Errno) -> Error {
    Error::os(e, None)
}

fn pem(label: &str, data: &[u8]) -> Erased {
    let text = Erased::from(base64mem_full(data, Some(64)).into_bytes());
    let mut pem = format!("-----BEGIN {label}-----\n").into_bytes();
    // Not to be moved, or else a copy stays behind.
    pem.reserve_exact(text.len() + label.len() + 32);
    pem.extend_from_slice(&text);
    if !pem.ends_with(b"\n") {
        pem.push(b'\n');
    }
    pem.extend_from_slice(format!("-----END {label}-----\n").as_bytes());
    Erased::from(pem)
}

/// The private key as PKCS#1 has it, which is what is in the middle of the PKCS#8 that the library gives us.
fn traditional_pem(key: &Pkey) -> Result<Erased> {
    let pkcs8 = Erased::from(key.to_pem().map_err(crypto_error)?);
    let text = String::from_utf8_lossy(&pkcs8);
    let encoded: String = text.lines().filter(|l| !l.starts_with('-')).collect();
    let encoded = Erased::from(encoded.into_bytes());
    let data = Erased::from(unbase64mem(&encoded).map_err(crypto_error)?);
    let inner = || {
        let (_, mut fields, _) = der::read(&mut &data[..])?;
        let _version = der::read(&mut fields)?;
        let _algorithm = der::read(&mut fields)?;
        let (tag, key, _) = der::read(&mut fields)?;
        (tag == der::OCTET_STRING).then_some(key)
    };
    let inner = inner().ok_or_else(|| Error::value("The library has made a strange key"))?;
    Ok(pem("RSA PRIVATE KEY", inner))
}

/// `t` is in seconds since 1970.
fn der_time(t: i64) -> Result<Vec<u8>> {
    let out_of_range = || Error::other("OverflowError", "date value out of range");
    let usec = u64::try_from(t)
        .ok()
        .and_then(|t| t.checked_mul(USEC_PER_SEC))
        .ok_or_else(out_of_range)?;
    let tm = localtime_or_gmtime_usec(usec, true).map_err(crypto_error)?;
    let rest = format!(
        "{:02}{:02}{:02}{:02}{:02}Z",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    );
    match tm.tm_year + 1900 {
        // Two digits are enough for these.
        year @ 1950..2050 => Ok(tlv(der::UTC_TIME, format!("{:02}{rest}", year % 100))),
        year @ 2050..10000 => Ok(tlv(der::GENERALIZED_TIME, format!("{year}{rest}"))),
        _ => Err(out_of_range()),
    }
}

/// A certificate that the key itself has signed, in DER
fn make_certificate(key: &Pkey, common_name: &str, days: i64) -> Result<Vec<u8>> {
    let sequence = |parts: &[&[u8]]| tlv(der::SEQUENCE, parts.concat());
    let now = (now(libc::CLOCK_REALTIME) / USEC_PER_SEC).cast_signed();
    if days < 0 {
        return Err(Error::value(
            "The not valid after date must be after the not valid before date.",
        ));
    }
    let end = days
        .checked_mul(DAY)
        .and_then(|d| d.checked_add(now))
        .unwrap_or(i64::MAX);

    // 159 bits, so that it is a positive number of 20 bytes at most.
    let mut serial = [0; 20];
    random_bytes(&mut serial);
    serial[0] = serial[0] >> 1 | 1;
    let name = tlv(
        der::SET,
        sequence(&[&oid(OID_COMMON_NAME), &tlv(UTF8_STRING, common_name)]),
    );
    let name = sequence(&[&name]);
    let algorithm = sequence(&[&oid(OID_SHA256_WITH_RSA), der::NULL]);
    // It is no certificate of an authority.
    let constraints = sequence(&[
        &oid(OID_BASIC_CONSTRAINTS),
        &tlv(BOOLEAN, [0xff]),
        &tlv(der::OCTET_STRING, sequence(&[])),
    ]);
    let public_key = key.public_to_der().map_err(crypto_error)?;
    let tbs = sequence(&[
        &tlv(der::context(0), tlv(der::INTEGER, [2])),
        &tlv(der::INTEGER, serial),
        &algorithm,
        &name,
        &sequence(&[&der_time(now)?, &der_time(end)?]),
        &name,
        &public_key,
        &tlv(der::context(3), sequence(&[&constraints])),
    ]);
    let signature = digest_and_sign(Some("SHA256"), key, &tbs).map_err(crypto_error)?;
    // Without unused bits in the last byte
    let signature = tlv(der::BIT_STRING, [&[0], &signature[..]].concat());
    Ok(sequence(&[&tbs, &algorithm, &signature]))
}

/// The name of this machine with its domain, as far as the resolver knows it: `socket.getfqdn()`.
fn fully_qualified_name() -> String {
    let name = gethostname_malloc();
    let Ok(host) = CString::new(name.as_str()) else {
        return name;
    };
    let mut list = null_mut();
    // SAFETY: the name is a string, NULL stands for no service and no hints, and the list is written.
    if unsafe { libc::getaddrinfo(host.as_ptr(), null(), null(), &raw mut list) } != 0 {
        return name;
    }
    let mut full = [0; libc::NI_MAXHOST as usize];
    // SAFETY: the list has at least one element if the call succeeds.
    let first = unsafe { &*list };
    // SAFETY: the address and its size belong together, and the size of the buffer is right.
    let r = unsafe {
        libc::getnameinfo(
            first.ai_addr,
            first.ai_addrlen,
            full.as_mut_ptr(),
            libc::NI_MAXHOST,
            null_mut(),
            0,
            libc::NI_NAMEREQD,
        )
    };
    // SAFETY: getaddrinfo() has made the list, and nothing uses it any more.
    unsafe { libc::freeaddrinfo(list) };
    if r != 0 {
        return name;
    }
    // SAFETY: the call has written a string.
    let full = unsafe { CStr::from_ptr(full.as_ptr()) }.to_string_lossy();
    if full.contains('.') {
        full.into_owned()
    } else {
        name
    }
}

fn common_name(ns: &Namespace) -> Result<String> {
    if let Some(name) = &ns.sb_cert_common_name {
        let name = python::encode(name)?;
        if name.is_empty() {
            return Err(Error::value(
                "--secureboot-certificate-common-name= must not be empty",
            ));
        }
        if name.len() > COMMON_NAME_MAX_LEN {
            return Err(Error::value(format!(
                "--secureboot-certificate-common-name= is longer than {COMMON_NAME_MAX_LEN} bytes: {}",
                repr(name)
            )));
        }
        return Ok(name.into());
    }
    let mut name = format!("SecureBoot signing key on host {}", fully_qualified_name());
    if name.chars().count() > COMMON_NAME_MAX_LEN {
        name = name.chars().take(COMMON_NAME_MAX_LEN - 3).collect();
        name.push_str("...");
    }
    Ok(name)
}

/// `path.resolve()`: without links, as far as it exists
fn resolve(path: &OsStr) -> Result<PathBuf> {
    let mut resolved = std::env::current_dir().map_err(|e| Error::io(&e, Path::new(path)))?;
    let mut rest: Vec<PathBuf> = vec![path.into()];
    let mut links = 0;
    while let Some(next) = rest.pop() {
        let mut components = next.components();
        match components.next() {
            None => continue,
            Some(Component::RootDir | Component::Prefix(_)) => resolved = "/".into(),
            Some(Component::CurDir) => {}
            Some(Component::ParentDir) => {
                resolved.pop();
            }
            Some(Component::Normal(name)) => {
                resolved = resolved.join(name);
                if let Ok(target) = fs::read_link(&resolved) {
                    links += 1;
                    if links > 40 {
                        let message = format!("Symlink loop from {}", path.display());
                        return Err(Error::other("RuntimeError", message));
                    }
                    resolved.pop();
                    rest.push(components.as_path().into());
                    rest.push(target);
                    continue;
                }
            }
        }
        rest.push(components.as_path().into());
    }
    Ok(resolved)
}

/// Neither may any of them exist, nor may two of them have the same path, unless it is the same pair of keys again.
pub fn check_cert_and_keys_nonexistent(ns: &Namespace) -> Result {
    let secure_boot = |s: &Option<Source>| {
        s.as_ref()
            .filter(|s| s.is_set())
            .map(|s| s.as_os_str().to_owned())
    };
    let (key, certificate) = (secure_boot(&ns.sb_key), secure_boot(&ns.sb_cert));
    let groups = key_groups(ns, false);

    type Owner = (&'static str, [Option<PathBuf>; 2], usize);
    let mut outputs: Map<PathBuf, Owner> = Map::new();
    let is_set = |p: &&std::ffi::OsString| !p.is_empty();
    let pairs = std::iter::once(("SecureBoot", &key, &certificate))
        .chain(groups.iter().map(|g| ("PCR", &g.private, &g.public)));
    for (kind, private, public) in pairs {
        let resolve = |p: &Option<std::ffi::OsString>| {
            p.as_ref().filter(is_set).map(|p| resolve(p)).transpose()
        };
        let pair = [resolve(private)?, resolve(public)?];
        for (role, path) in pair.iter().enumerate() {
            let Some(path) = path else {
                continue;
            };
            let owner = (kind, pair.clone(), role);
            if outputs.get(path).is_some_and(|there| *there != owner) {
                return Err(Error::value(format!(
                    "Conflicting key output path: {}",
                    path.display()
                )));
            }
            outputs.insert(path.clone(), owner);
        }
    }

    let all = [&key, &certificate].into_iter().chain(
        groups
            .iter()
            .flat_map(|g| [&g.private, &g.public, &g.certificate]),
    );
    for path in all.flatten().filter(is_set) {
        if Path::new(path).exists() {
            return Err(Error::value(format!("{} is present", path.display())));
        }
    }
    Ok(())
}

fn write_file(path: &OsStr, data: &[u8], mode: u32) -> Result {
    let path = python::path(path);
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(&path)
        .and_then(|mut f| f.write_all(data))
        .map_err(|e| Error::io(&e, &path))
}

/// Writes keys and certificates to the paths that are read otherwise.
pub fn generate_keys(ns: &Namespace) -> Result {
    let mut work = false;
    let set = |s: &Option<Source>| s.clone().filter(Source::is_set);
    if let (Some(key_path), Some(certificate_path)) = (set(&ns.sb_key), set(&ns.sb_cert)) {
        let name = common_name(ns)?;
        let key = Pkey::generate_rsa(KEY_BITS).map_err(crypto_error)?;
        let certificate = make_certificate(&key, &name, ns.sb_cert_validity)?;
        let (key_path, certificate_path) = (key_path.as_os_str(), certificate_path.as_os_str());
        eprintln!("Writing SecureBoot private key to {}", key_path.display());
        write_file(key_path, &traditional_pem(&key)?, 0o600)?;
        eprintln!(
            "Writing SecureBoot certificate to {}",
            certificate_path.display()
        );
        write_file(certificate_path, &pem("CERTIFICATE", &certificate), 0o666)?;
        work = true;
    }

    let mut generated = Vec::new();
    for group in key_groups(ns, false) {
        let private = group.private.ok_or_else(|| {
            Error::other(
                "TypeError",
                "argument should be a str or an os.PathLike object where __fspath__ returns a str, not 'NoneType'",
            )
        })?;
        let public = group.public.filter(|p| !p.is_empty());
        let pair = (
            resolve(&private)?,
            public.as_ref().map(|p| resolve(p)).transpose()?,
        );
        if generated.contains(&pair) {
            continue;
        }
        generated.push(pair);

        let key = Pkey::generate_rsa(KEY_BITS).map_err(crypto_error)?;
        eprintln!(
            "Writing private key for PCR signing to {}",
            private.display()
        );
        write_file(&private, &traditional_pem(&key)?, 0o600)?;
        if let Some(public) = public {
            eprintln!("Writing public key for PCR signing to {}", public.display());
            let text = openssl_pubkey_to_pem(&key).map_err(crypto_error)?;
            write_file(&public, text.as_bytes(), 0o666)?;
        }
        work = true;
    }
    if !work {
        return Err(Error::value(
            "genkey: --secureboot-private-key=/--secureboot-certificate= or --pcr-private-key/--pcr-public-key must be specified",
        ));
    }
    Ok(())
}
