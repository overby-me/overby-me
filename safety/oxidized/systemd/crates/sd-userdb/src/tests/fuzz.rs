//! Upstream's `fuzz-user-record.c`, see `fuzz-harness`, and the same for groups.

use crate::{GroupRecord, UserRecord, UserRecordLoadFlags};
use fuzz_harness::Target;
use sd_basic::log::fuzz_setup_logging;
use sd_varlink::json::{self, ParseFlags};

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_user_record() {
    fuzz_setup_logging();
    let flags = UserRecordLoadFlags::LOAD_FULL | UserRecordLoadFlags::PERMISSIVE;
    Target::new("fuzz-user-record").run(|data| {
        let Ok(v) = json::parse(data, ParseFlags::empty()) else {
            return;
        };
        if let Ok(ur) = UserRecord::load(&v, flags) {
            let _ = ur.clone_with(UserRecordLoadFlags::LOAD_FULL);
            let _ = ur.test_blocked();
            let _ = ur.test_password_change_required();
            let _ = ur.can_authenticate();
            let _ = ur.luks_discard();
            let _ = ur.drop_caches();
        }
        if let Ok(gr) = GroupRecord::load(&v, flags) {
            let _ = gr.clone_with(UserRecordLoadFlags::LOAD_FULL);
        }
    });
}
