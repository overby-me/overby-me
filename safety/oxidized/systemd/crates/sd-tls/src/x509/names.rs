//! What both ways to judge certificates have in common: the reading of a name, GnuTLS' text of it, and curl's idea of who a host is.

use std::net::IpAddr;

use sd_basic::hexdecoct::hexmem;

pub(super) const SEQUENCE: u8 = 0x30;
pub(super) const SET: u8 = 0x31;
pub(super) const OID: u8 = 0x06;
pub(super) const UTF8_STRING: u8 = 0x0c;
pub(super) const NUMERIC_STRING: u8 = 0x12;
pub(super) const PRINTABLE_STRING: u8 = 0x13;
pub(super) const TELETEX_STRING: u8 = 0x14;
pub(super) const IA5_STRING: u8 = 0x16;
pub(super) const UNIVERSAL_STRING: u8 = 0x1c;
pub(super) const BMP_STRING: u8 = 0x1e;

/// A sequence of DER values.
#[derive(Clone, Copy)]
pub(super) struct Der<'a>(pub(super) &'a [u8]);

pub(super) struct Value<'a> {
    pub(super) tag: u8,
    pub(super) content: &'a [u8],
    /// Including tag and length
    pub(super) whole: &'a [u8],
}

impl<'a> Der<'a> {
    pub(super) fn value(&mut self) -> Option<Value<'a>> {
        let data = self.0;
        let (tag, first) = (*data.first()?, *data.get(1)? as usize);
        // Nothing in a certificate has a tag of more than one byte.
        if tag & 0x1f == 0x1f {
            return None;
        }
        let (header, len) = match first {
            ..=0x7f => (2, first),
            0x81..=0x84 => {
                let digits = data.get(2..2 + (first & 0x7f))?;
                (
                    2 + digits.len(),
                    digits.iter().fold(0usize, |n, d| n << 8 | *d as usize),
                )
            }
            _ => return None,
        };
        let end = header.checked_add(len)?;
        let content = data.get(header..end)?;
        self.0 = &data[end..];
        Some(Value {
            tag,
            content,
            whole: &data[..end],
        })
    }

    pub(super) fn expect(&mut self, tag: u8) -> Option<Value<'a>> {
        self.value().filter(|v| v.tag == tag)
    }
}

/// `None` as an item stands for a syntax error, after which there is nothing more.
impl<'a> Iterator for Der<'a> {
    type Item = Option<Value<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.0.is_empty() {
            return None;
        }
        let v = self.value();
        if v.is_none() {
            self.0 = &[];
        }
        Some(v)
    }
}

/// What is in a value, of which we know that it is one
#[cfg(not(crypto_in_rust))]
pub(super) fn contents(der: &[u8]) -> &[u8] {
    Der(der).value().map_or(&[], |v| v.content)
}

/// A name with its tag and length
#[cfg(not(crypto_in_rust))]
pub(super) fn from_der(der: &[u8]) -> Option<Name> {
    parse_name(Der(der).expect(SEQUENCE)?.content)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Attribute {
    pub(super) oid: Vec<u8>,
    pub(super) tag: u8,
    pub(super) value: Vec<u8>,
    pub(super) whole: Vec<u8>,
}

/// Relative distinguished names, most of which have one attribute.
pub(super) type Name = Vec<Vec<Attribute>>;

pub(super) fn parse_name(name: &[u8]) -> Option<Name> {
    Der(name)
        .map(|rdn| {
            let rdn = rdn.filter(|v| v.tag == SET)?;
            Der(rdn.content)
                .map(|a| {
                    let mut a = Der(a.filter(|v| v.tag == SEQUENCE)?.content);
                    let (oid, value) = (a.expect(OID)?, a.value()?);
                    Some(Attribute {
                        oid: oid.content.to_vec(),
                        tag: value.tag,
                        value: value.content.to_vec(),
                        whole: value.whole.to_vec(),
                    })
                })
                .collect()
        })
        .collect()
}

/// curl's `Curl_cert_hostcheck()`: a wildcard stands for the whole first label only.
pub(super) fn hostcheck(pattern: &[u8], host: &str) -> bool {
    let pattern = pattern.strip_suffix(b".").unwrap_or(pattern);
    let host = host.strip_suffix('.').unwrap_or(host).as_bytes();
    let Some(suffix) = pattern.strip_prefix(b"*.") else {
        return !pattern.is_empty() && pattern.eq_ignore_ascii_case(host);
    };
    if !suffix.contains(&b'.')
        || std::str::from_utf8(host).is_ok_and(|h| h.parse::<IpAddr>().is_ok())
    {
        return false;
    }
    host.iter()
        .position(|c| *c == b'.')
        .is_some_and(|i| i > 0 && host[i + 1..].eq_ignore_ascii_case(suffix))
}

pub(super) fn oid_to_string(oid: &[u8]) -> String {
    let mut numbers = Vec::new();
    let mut n = 0u128;
    for b in oid {
        n = n << 7 | u128::from(b & 0x7f);
        if b & 0x80 == 0 {
            if numbers.is_empty() {
                let first = (n / 40).min(2);
                numbers.push(first.to_string());
                n -= first * 40;
            }
            numbers.push(n.to_string());
            n = 0;
        }
    }
    numbers.join(".")
}

/// GnuTLS' table: how an attribute is called, and which type of string it has, 0 for any.
pub(super) fn attribute_name(oid: &str) -> Option<(&'static str, u8)> {
    Some(match oid {
        "1.3.6.1.5.5.7.9.2" => ("placeOfBirth", 0),
        "1.3.6.1.5.5.7.9.3" => ("gender", PRINTABLE_STRING),
        "1.3.6.1.5.5.7.9.4" => ("countryOfCitizenship", PRINTABLE_STRING),
        "1.3.6.1.5.5.7.9.5" => ("countryOfResidence", PRINTABLE_STRING),
        "2.5.4.6" => ("C", PRINTABLE_STRING),
        "2.5.4.9" => ("street", 0),
        "2.5.4.12" => ("title", 0),
        "2.5.4.10" => ("O", 0),
        "2.5.4.11" => ("OU", 0),
        "2.5.4.3" => ("CN", 0),
        "2.5.4.7" => ("L", 0),
        "2.5.4.8" => ("ST", 0),
        "2.5.4.13" => ("description", 0),
        "2.5.4.5" => ("serialNumber", PRINTABLE_STRING),
        "2.5.4.20" => ("telephoneNumber", PRINTABLE_STRING),
        "2.5.4.4" => ("surName", 0),
        "2.5.4.43" => ("initials", 0),
        "2.5.4.44" => ("generationQualifier", 0),
        "2.5.4.42" => ("givenName", 0),
        "2.5.4.65" => ("pseudonym", 0),
        "2.5.4.46" => ("dnQualifier", PRINTABLE_STRING),
        "2.5.4.17" => ("postalCode", 0),
        "2.5.4.41" => ("name", 0),
        "2.5.4.15" => ("businessCategory", 0),
        "0.9.2342.19200300.100.1.25" => ("DC", IA5_STRING),
        "0.9.2342.19200300.100.1.1" => ("UID", 0),
        "1.2.840.113556.1.4.656" => ("userPrincipalName", 0),
        "1.3.6.1.4.1.311.60.2.1.1" => ("jurisdictionOfIncorporationLocalityName", 0),
        "1.3.6.1.4.1.311.60.2.1.2" => ("jurisdictionOfIncorporationStateOrProvinceName", 0),
        "1.3.6.1.4.1.311.60.2.1.3" => ("jurisdictionOfIncorporationCountryName", PRINTABLE_STRING),
        "1.2.840.113549.1.9.1" => ("EMAIL", IA5_STRING),
        "1.3.6.1.5.5.7.8.5" => ("XmppAddr", UTF8_STRING),
        "1.2.643.100.1" => ("OGRN", NUMERIC_STRING),
        "1.2.643.100.3" => ("SNILS", NUMERIC_STRING),
        "1.2.643.100.5" => ("OGRNIP", NUMERIC_STRING),
        "1.2.643.3.131.1.1" => ("INN", NUMERIC_STRING),
        _ => return None,
    })
}

pub(super) fn bmp_to_utf8(value: &[u8]) -> Option<String> {
    let units: Vec<u16> = value
        .chunks(2)
        .map(|c| Some(u16::from_be_bytes(c.try_into().ok()?)))
        .collect::<Option<_>>()?;
    String::from_utf16(&units).ok()
}

/// `KEY=value`, escaped as in RFC 4514
pub(super) fn attribute_to_string(a: &Attribute) -> Option<String> {
    let oid = oid_to_string(&a.oid);
    let hex = |data: &[u8]| Some(format!("#{}", hexmem(data)));
    let (name, tag) = attribute_name(&oid).unzip();
    let name = name.unwrap_or(&oid);
    let value = match (tag, a.tag) {
        (Some(0), _) if a.value.is_empty() => return None,
        (Some(0), BMP_STRING) => bmp_to_utf8(&a.value).or_else(|| hex(&a.value))?,
        (Some(0), UNIVERSAL_STRING) => hex(&a.value)?,
        (Some(0), TELETEX_STRING) if !a.value.iter().all(|c| (0x20..0x7f).contains(c)) => {
            hex(&a.value)?
        }
        (Some(0), TELETEX_STRING | PRINTABLE_STRING | UTF8_STRING | IA5_STRING) => {
            String::from_utf8_lossy(&a.value).into_owned()
        }
        (Some(wanted), is) if wanted == is => String::from_utf8_lossy(&a.value).into_owned(),
        // What does not have the type it should have is shown as it is.
        _ => return Some(format!("{name}={}", hex(&a.whole)?)),
    };
    if value.contains('\0') {
        return Some(format!("{name}={}", hex(&a.whole)?));
    }

    let mut out = format!("{name}=");
    let last = value.len().wrapping_sub(1);
    for (i, c) in value.char_indices() {
        if matches!(c, ',' | '+' | '"' | '\\' | '<' | '>' | ';')
            || i == 0 && matches!(c, '#' | ' ')
            || i == last && c == ' '
        {
            out.push('\\');
        }
        out.push(c);
    }
    Some(out)
}

/// `gnutls_x509_crt_get_dn()`. `None` if there is no name, or none that can be written down.
pub(super) fn distinguished_name(name: &Name) -> Option<String> {
    let rdns: Vec<String> = name
        .iter()
        .map(|rdn| {
            rdn.iter()
                .map(attribute_to_string)
                .collect::<Option<Vec<_>>>()
                .map(|a| a.join("+"))
        })
        .collect::<Option<_>>()?;
    (!rdns.is_empty()).then(|| rdns.join(","))
}

/// Which name of a certificate a host has
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Matched {
    Alternative,
    /// There is no name of a host among the alternative ones.
    Common,
}

/// What curl's `ossl_verifyhost()` says about the server that `host` should be.
pub(super) fn verify_host<'a>(
    dns: impl IntoIterator<Item = &'a [u8]>,
    ip: impl IntoIterator<Item = &'a [u8]>,
    common_name: Option<String>,
    host: &str,
) -> Result<Matched, String> {
    let address: Option<IpAddr> = host.parse().ok();
    let what = match address {
        None => "hostname",
        Some(IpAddr::V4(_)) => "IPv4 address",
        Some(IpAddr::V6(_)) => "IPv6 address",
    };
    let bytes = match address {
        None => Vec::new(),
        Some(IpAddr::V4(a)) => a.octets().to_vec(),
        Some(IpAddr::V6(a)) => a.octets().to_vec(),
    };
    let (mut has_name, mut matches) = (false, false);
    for pattern in dns {
        has_name = true;
        matches |= address.is_none() && hostcheck(pattern, host);
    }
    for ip in ip {
        has_name = true;
        matches |= address.is_some() && ip == bytes;
    }
    if matches {
        return Ok(Matched::Alternative);
    }
    if has_name {
        return Err(format!(
            "SSL: no alternative certificate subject name matches target {what} '{host}'"
        ));
    }
    let Some(cn) = common_name else {
        return Err("SSL: unable to obtain common name from peer certificate".into());
    };
    if cn.contains('\0') {
        return Err("SSL: illegal cert name field".into());
    }
    if !hostcheck(cn.as_bytes(), host) {
        return Err(format!(
            "SSL: certificate subject name '{cn}' does not match target hostname '{host}'"
        ));
    }
    Ok(Matched::Common)
}
