//! pam_systemd_loadkey.so: `src/login/pam_systemd_loadkey.c`. What it does is in `sd_pam_modules::{loadkey, setcred}`.

use sd_pam_modules::{loadkey, setcred};

sd_basic::pam_module! {
    pam_sm_authenticate: loadkey::authenticate,
    pam_sm_setcred: setcred,
}
