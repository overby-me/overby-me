//! pam_systemd.so: `src/login/pam_systemd.c`. What it does is in `sd_pam_modules::systemd`.

use sd_pam_modules::systemd;

sd_basic::pam_module! {
    pam_sm_open_session: systemd::open_session,
    pam_sm_close_session: systemd::close_session,
}
