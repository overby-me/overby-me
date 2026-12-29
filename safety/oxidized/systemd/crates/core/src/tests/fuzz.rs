//! Upstream's `fuzz-execute-serialize.c` and `fuzz-manager-serialize.c`, see `fuzz-harness`.

use crate::execute_serialize::{
    ExecInvocation, exec_deserialize_invocation, exec_serialize_invocation,
};
use crate::manager::tests::test_manager;
use crate::manager::{manager_override_log_level, manager_override_log_target};
use crate::manager_serialize::{manager_deserialize, manager_serialize};
use crate::namespace::PrivateTmp;
use fuzz_harness::{MemFile, Target};
use sd_basic::fdset::FdSet;
use sd_basic::log::{LOG_DEBUG, fuzz_setup_logging, log_get_target};
use std::fs::File;

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_execute_serialize() {
    fuzz_setup_logging();
    Target::new("fuzz-execute-serialize")
        .max_len(128 << 10)
        .run(|data| {
            let mut fds = FdSet::default();
            let Ok(mut invocation) = exec_deserialize_invocation(data, &mut fds) else {
                return;
            };
            // What is not set here is an assertion of the next function.
            invocation.context.private_var_tmp = Some(PrivateTmp::Disconnected);
            let ExecInvocation {
                context,
                command,
                params,
                runtime,
                cgroup_context,
            } = &invocation;
            let mut f = Vec::new();
            if exec_serialize_invocation(
                &mut f,
                &mut fds,
                context,
                command,
                params,
                Some(runtime),
                Some(cgroup_context),
            )
            .is_ok()
            {
                let _ = exec_deserialize_invocation(&f, &mut fds);
            }
        });
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_manager_serialize() {
    fuzz_setup_logging();
    let mut null = File::options().write(true).open("/dev/null").unwrap();
    Target::new("fuzz-manager-serialize").run(|data| {
        let mut m = test_manager();
        // Or else the input could set them.
        manager_override_log_level(&mut m, LOG_DEBUG);
        manager_override_log_target(&mut m, log_get_target());
        let mut fds = FdSet::default();
        let _ = manager_deserialize(
            &mut m,
            &mut File::from(MemFile::new(data).into_fd()),
            &mut fds,
        );
        let _ = manager_serialize(&mut m, &mut null, &mut fds, true);
        let _ = manager_serialize(&mut m, &mut null, &mut fds, false);
    });
}
