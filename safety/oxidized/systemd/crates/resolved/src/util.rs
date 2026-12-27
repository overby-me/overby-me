//! The hostname, as DNS wants it.

use sd_basic::hostname_setup::gethostname_strict;
use sd_basic::hostname_util::is_localhost;
use sd_basic::log::LOG_DEBUG;
use sd_basic::{Errno, Result, log_debug, log_debug_errno};
use sd_dns::dns_domain::{DnsLabelFlags, dns_label_escape, dns_label_unescape};
use sd_dns::idn_util::{dlopen_idn, idn2_to_unicode};

/// The full name, and its first label. An error if that is "localhost".
pub fn resolve_system_hostname() -> Result<(String, String)> {
    let h =
        gethostname_strict().map_err(|e| log_debug_errno!(e, "Can't determine system hostname"))?;

    let mut label = dns_label_unescape(&mut &*h, DnsLabelFlags::empty())
        .map_err(|e| log_debug_errno!(e, "Failed to unescape hostname"))?;
    if label.is_empty() {
        log_debug!("Couldn't find a single label in hostname.");
        return Err(Errno::EINVAL);
    }
    if dlopen_idn(LOG_DEBUG).is_ok() {
        label = idn2_to_unicode(&label, LOG_DEBUG)?.into_bytes();
    }
    let n =
        dns_label_escape(&label).map_err(|e| log_debug_errno!(e, "Failed to escape hostname"))?;

    if is_localhost(&n) {
        log_debug!("System hostname is 'localhost', ignoring.");
        return Err(Errno::EINVAL);
    }
    Ok((h, n))
}
