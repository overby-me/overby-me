//! `dns_name_apply_idna()` of `src/shared/dns-domain.c`, which is here because networkd needs it as well.

use sd_basic::{Errno, Result, log_debug};
use sd_idn::{Error, Mode, to_ascii, to_unicode};

/// The name as it is in the DNS. `None` if it is to be used as it is.
pub fn dns_name_apply_idna(name: &str) -> Result<Option<String>> {
    if name.contains('\0') {
        return Err(Errno::EINVAL);
    }

    // IDNA 2008, and if that does not allow the characters, 2003.
    let result = to_ascii(name, Mode::Nontransitional).or_else(|e| match e {
        Error::Disallowed => to_ascii(name, Mode::Transitional),
        e => Err(e),
    });
    let result = match result {
        Ok(result) => result,
        Err(e) => {
            log_debug!("idn2_lookup_u8(\"{name}\") failed: {}/{e}", e.number());
            return match e {
                // IDNA 2008 forbids some names with two hyphens that do exist.
                Error::TwoHyphens => Ok(None),
                Error::NameTooBig | Error::LabelTooBig => Err(Errno::ENOSPC),
                _ => Err(Errno::EINVAL),
            };
        }
    };
    log_debug!("idn2_lookup_u8: {name} → {result}");

    if !name.starts_with("xn--") {
        match to_unicode(&result) {
            Err(e) => {
                log_debug!(
                    "idn2_to_unicode_8z8z(\"{result}\") failed: {}/{e}",
                    e.number()
                );
                return Ok(None);
            }
            Ok(s) if s != name => {
                log_debug!("idn2 roundtrip failed: \"{name}\" → \"{result}\" → \"{s}\", ignoring.");
                return Ok(None);
            }
            Ok(_) => {}
        }
    }
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dns_domain::dns_name_equal;

    #[test]
    fn apply_idna() {
        for (name, expected) in [
            ("", ""),
            ("foo", "foo"),
            ("foo.", "foo"),
            ("foo.bar", "foo.bar"),
            ("foo.bar.", "foo.bar"),
            ("föö", "xn--f-1gaa"),
            ("föö.", "xn--f-1gaa"),
            ("föö.bär", "xn--f-1gaa.xn--br-via"),
            ("föö.bär.", "xn--f-1gaa.xn--br-via"),
            ("xn--f-1gaa.xn--br-via", "xn--f-1gaa.xn--br-via"),
        ] {
            let result = dns_name_apply_idna(name).unwrap().unwrap();
            assert_eq!(
                dns_name_equal(&result, expected),
                Ok(true),
                "{name}: {result}"
            );
        }
        // Versions of the library differ in whether they accept these.
        for name in [
            "_443._tcp.fedoraproject.org",
            "_443",
            "gateway",
            "_gateway",
            "r3---sn-ab5l6ne7.googlevideo.com",
        ] {
            dns_name_apply_idna(name).unwrap();
        }
    }
}
