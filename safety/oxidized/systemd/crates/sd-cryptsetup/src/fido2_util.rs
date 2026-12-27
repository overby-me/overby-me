//! `src/shared/fido2-util.c`: the salt that a FIDO2 token makes a secret from.

use nix::fcntl::AT_FDCWD;
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::random_util::{crypto_random_bytes_allocate_iovec, random_u64};
use sd_basic::{Errno, Result, log_error_errno};
use sd_shared::log_error_synthetic;

use crate::libfido2_util::FIDO2_SALT_SIZE;

pub fn fido2_generate_salt() -> Result<Vec<u8>> {
    crypto_random_bytes_allocate_iovec(FIDO2_SALT_SIZE)
        .map_err(|e| log_error_errno!(e, "Failed to generate FIDO2 salt"))
}

/// If it is a socket, the address of our end says who asks: `client` is the program, and `node` what it is about.
pub fn fido2_read_salt_file(
    filename: &str,
    offset: u64,
    client: &str,
    node: &str,
) -> Result<Vec<u8>> {
    type F = ReadFullFileFlags;
    let wrong_size = |e| {
        log_error_synthetic!(
            e,
            "FIDO2 salt file must contain exactly {FIDO2_SALT_SIZE} bytes."
        )
    };
    let bind_name = format!("@{:x}/{client}-fido2-salt/{node}", random_u64());
    let salt = read_full_file_full(
        AT_FDCWD,
        filename,
        Some(offset).filter(|o| *o != 0),
        Some(FIDO2_SALT_SIZE),
        F::SECURE | F::WARN_WORLD_READABLE | F::CONNECT_SOCKET | F::FAIL_WHEN_LARGER,
        Some(&bind_name),
    )
    .map_err(|e| match e {
        Errno::E2BIG => wrong_size(e),
        e => log_error_errno!(e, "Reading FIDO2 salt file '{filename}' failed"),
    })?;
    if salt.len() != FIDO2_SALT_SIZE {
        return Err(wrong_size(Errno::EINVAL));
    }
    Ok(salt)
}
