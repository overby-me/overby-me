//! Upstream's `fuzz-systemctl-parse-argv.c`, see `fuzz-harness`.

use crate::systemctl::{Context, systemctl_dispatch_parse_argv};
use fuzz_harness::Target;
use sd_basic::log::{LOG_DEBUG, LOG_ERR, fuzz_setup_logging};
use sd_basic::nulstr_util::strv_parse_nulstr;
use sd_basic::stdio::stdout;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_systemctl_parse_argv() {
    fuzz_setup_logging();
    Target::new("fuzz-systemctl-parse-argv")
        .max_len(16 << 10)
        .quiet()
        .run(|data| {
            let argv: Vec<OsString> = strv_parse_nulstr(data)
                .into_iter()
                .map(|a| OsStr::from_bytes(a).to_owned())
                .collect();
            if argv.is_empty() || argv.len() > 1024 {
                return;
            }
            let _ =
                systemctl_dispatch_parse_argv(&mut Context::default(), argv, LOG_DEBUG - LOG_ERR);
            let _ = stdout().flush();
        });
}
