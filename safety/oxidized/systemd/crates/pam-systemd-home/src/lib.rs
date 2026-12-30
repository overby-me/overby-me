//! pam_systemd_home.so: `src/home/pam_systemd_home.c`. What it does is in `sd_pam_modules::{home, setcred}`.

use sd_pam_modules::{home, setcred};

sd_basic::pam_module! {
    pam_sm_authenticate: home::authenticate,
    pam_sm_setcred: setcred,
    pam_sm_acct_mgmt: home::acct_mgmt,
    pam_sm_open_session: home::open_session,
    pam_sm_close_session: home::close_session,
    pam_sm_chauthtok: home::chauthtok,
}
