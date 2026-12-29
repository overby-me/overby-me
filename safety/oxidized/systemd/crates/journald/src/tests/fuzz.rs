//! Upstream's `fuzz-journald-*.c`, see `fuzz-harness`.

use crate::audit::process_audit_string;
use crate::config::{Storage, manager_merge_configs};
use crate::kmsg::dev_kmsg_record;
use crate::manager::Manager;
use crate::native::{manager_process_native_file, manager_process_native_message};
use crate::stream::{stdout_stream_install, stdout_stream_terminate};
use crate::syslog::manager_process_syslog_message;
use fuzz_harness::{MemFile, Target};
use nix::sys::socket::{AddressFamily, SockFlag, SockType, socketpair};
use nix::unistd::{getegid, geteuid, write};
use sd_basic::io_util::fd_wait_for_event;
use sd_basic::log::fuzz_setup_logging;
use sd_basic::memfd_util::memfd_new_and_seal;
use sd_basic::process_util::getpid_cached;
use sd_basic::time::USEC_INFINITY;
use std::os::fd::AsFd;

/// Keeps nothing of what it gets, and tells nobody.
fn dummy_manager() -> Manager {
    let mut m = Manager::new().unwrap();
    manager_merge_configs(&mut m);
    m.config.storage = Storage::None;
    m.config.forward_to_wall = false;
    m
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_journald_audit() {
    fuzz_setup_logging();
    Target::new("fuzz-journald-audit")
        .run(|data| process_audit_string(&mut dummy_manager(), 0, data));
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_journald_kmsg() {
    fuzz_setup_logging();
    Target::new("fuzz-journald-kmsg").run(|data| dev_kmsg_record(&mut dummy_manager(), data));
}

/// Upstream has no corpus for it, but the format is that of the next one.
#[test]
#[ignore = "takes long"]
fn fuzz_journald_native() {
    fuzz_setup_logging();
    Target::without_corpus("fuzz-journald-native")
        .seeds([
            "MESSAGE=foo\nPRIORITY=3\nCODE_FILE=a.c\nCODE_LINE=12\nOBJECT_PID=1\nCOREDUMP_UNIT=x.service\n",
            "MESSAGE\n\x03\0\0\0\0\0\0\0a\nb\nFOO=bar\n\nMESSAGE=second\n__REALTIME_TIMESTAMP=1\n",
        ])
        .run(|data| manager_process_native_message(&mut dummy_manager(), data, None, None, None));
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_journald_native_fd() {
    fuzz_setup_logging();
    let ucred = libc::ucred {
        pid: getpid_cached(),
        uid: geteuid().as_raw(),
        gid: getegid().as_raw(),
    };
    Target::new("fuzz-journald-native-fd").run(|data| {
        let mut m = dummy_manager();
        let sealed = memfd_new_and_seal(None, data).unwrap();
        let _ = manager_process_native_file(&mut m, sealed.as_fd(), Some(&ucred), None, None);
        // Is read instead of mapped.
        let _ = manager_process_native_file(
            &mut m,
            MemFile::new(data).as_fd(),
            Some(&ucred),
            None,
            None,
        );
    });
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_journald_stream() {
    fuzz_setup_logging();
    Target::new("fuzz-journald-stream").run(|data| {
        if data.is_empty() {
            return;
        }
        let flags = SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK;
        let (ours, theirs) =
            socketpair(AddressFamily::Unix, SockType::Stream, None, flags).unwrap();
        let fd = ours.try_clone().unwrap();
        let mut m = dummy_manager();
        let id = stdout_stream_install(&mut m, ours).unwrap();
        assert_eq!(write(&theirs, data), Ok(data.len()));
        while m.stdout_streams.contains_key(&id)
            && fd_wait_for_event(fd.as_fd(), libc::POLLIN, 0).is_ok_and(|e| e & libc::POLLIN != 0)
        {
            sd_event::run(&mut m, USEC_INFINITY).unwrap();
        }
        stdout_stream_terminate(&mut m, id);
    });
}

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_journald_syslog() {
    fuzz_setup_logging();
    Target::new("fuzz-journald-syslog")
        .run(|data| manager_process_syslog_message(&mut dummy_manager(), data, None, None, None));
}
