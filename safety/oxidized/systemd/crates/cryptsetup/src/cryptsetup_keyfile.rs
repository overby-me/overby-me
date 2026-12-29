//! `src/cryptsetup/cryptsetup-keyfile.c`

use nix::fcntl::AT_FDCWD;
use sd_basic::fileio::{ReadFullFileFlags, read_full_file_full};
use sd_basic::memory_util::Erased;
use sd_basic::path_util::path_join;
use sd_basic::{Errno, Result, log_error_errno, log_warning_errno_field};

/// The key of a volume that names none: the first of these directories that has it. `None` if none of them does. It can be
/// a socket, for which `bind_name` says who asks.
pub fn find_key_file(
    key_file: &str,
    search_path: &[&str],
    bind_name: &str,
) -> Result<Option<Erased>> {
    type F = ReadFullFileFlags;
    for dir in search_path {
        let joined = path_join(&[dir, key_file]);
        match read_full_file_full(
            AT_FDCWD,
            &joined,
            None,
            None,
            F::SECURE | F::WARN_WORLD_READABLE | F::CONNECT_SOCKET,
            Some(bind_name),
        ) {
            Ok(key) => return Ok(Some(Erased::from(key))),
            Err(Errno::E2BIG) => {
                log_warning_errno_field!(
                    Errno::E2BIG,
                    "Key file '{key_file}' too large, ignoring."
                );
            }
            Err(Errno::ENOENT) => {}
            Err(e) => {
                return Err(log_error_errno!(e, "Failed to load key file '{key_file}'"));
            }
        }
    }
    Ok(None)
}
