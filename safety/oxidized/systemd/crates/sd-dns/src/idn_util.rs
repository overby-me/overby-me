//! `src/shared/idn-util.c`, whose library is `sd-idn` here.

use sd_basic::{Errno, Result, log_debug};

pub use libsystemd_network::idn_util::dns_name_apply_idna;

/// The Unicode form of a label or name that may be in the form for the DNS. `EUCLEAN` if it is not valid.
pub fn idn2_to_unicode(name: &[u8]) -> Result<String> {
    if name.contains(&0) {
        return Err(Errno::EINVAL);
    }
    let Ok(name) = str::from_utf8(name) else {
        // As recorded from libidn2.
        log_debug!("Failed to undo IDNA: string encoding error");
        return Err(Errno::EUCLEAN);
    };
    sd_idn::to_unicode(name).map_err(|e| {
        log_debug!("Failed to undo IDNA: {e}");
        Errno::EUCLEAN
    })
}

#[cfg(test)]
#[path = "tests/idn_util.rs"]
mod tests;
