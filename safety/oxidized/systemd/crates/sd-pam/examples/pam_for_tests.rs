//! libpam's functions, all of `sd_pam::capi`, as the shared library that Linux-PAM's own tests are linked against. Never installed: see
//! `tests/linux_pam.rs`. It has to be loaded with `$LD_PRELOAD`: by its own name it would be one libpam too many for the modules.

extern crate sd_pam;
