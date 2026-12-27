//! `src/core/efi-random.c`

use std::fs::File;
use std::os::fd::AsFd;

use sd_basic::chattr_util::{FS_IMMUTABLE_FL, chattr_fd};
use sd_basic::efivars::{efi_loader_variable, efivar_path};
use sd_basic::errno::errno_of;
use sd_basic::{Errno, log_warning_errno};

/// Keeps unprivileged users from using the token to identify the system, or to learn what we may
/// have credited to the entropy pool.
pub fn lock_down_efi_variables() {
    let f = match File::open(efivar_path(&efi_loader_variable("LoaderSystemToken"))) {
        Ok(f) => f,
        Err(e) => {
            if errno_of(&e) != Errno::ENOENT {
                log_warning_errno!(e, "Unable to open LoaderSystemToken EFI variable, ignoring");
            }
            return;
        }
    };
    if let Err(e) = chattr_fd(f.as_fd(), 0, FS_IMMUTABLE_FL) {
        log_warning_errno!(
            e,
            "Failed to drop FS_IMMUTABLE_FL from LoaderSystemToken EFI variable, ignoring"
        );
    }
    if let Err(e) = nix::sys::stat::fchmod(&f, nix::sys::stat::Mode::from_bits_truncate(0o600)) {
        log_warning_errno!(
            e,
            "Failed to reduce access mode of LoaderSystemToken EFI variable, ignoring"
        );
    }
}
