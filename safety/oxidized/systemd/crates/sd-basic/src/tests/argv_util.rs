use super::*;
use crate::process_util::{ProcessCmdlineFlags, pid_get_cmdline, pid_get_comm};

#[path = "alone.rs"]
mod alone;
use alone::{alone, forked};

/// `fits`: whether the name must fit, `None` if that depends on our original command line.
fn rename_and_check(name: &str, fits: Option<bool>) {
    let r = rename_process(name).unwrap();
    assert!(fits.is_none_or(|f| f == r), "{name}: {r}");
    let comm = pid_get_comm(0).unwrap();
    assert_eq!(comm, name[..name.len().min(TASK_COMM_LEN - 1)]);
    // Without privileges only the old memory can be overwritten.
    let cmdline = pid_get_cmdline(0, None, ProcessCmdlineFlags::empty()).unwrap();
    let host = std::fs::read_to_string("/proc/self/uid_map")
        .is_ok_and(|m| m.trim_end().ends_with("4294967295"));
    if host && have_effective_cap(CAP_SYS_RESOURCE) == Ok(true) {
        assert_eq!(cmdline, name);
    } else if r {
        assert!(cmdline.starts_with(name), "{cmdline}");
    }
}

#[test]
fn processes_are_renamed() {
    assert_eq!(rename_process(""), Err(Errno::EINVAL));
    assert_eq!(rename_process("a\0b"), Err(Errno::EINVAL));
    // Tests never run on the main thread.
    assert_eq!(rename_process("foo"), Err(Errno::EPERM));

    if !alone(module_path!(), "processes_are_renamed") {
        return;
    }
    forked(|| rename_and_check("foo", Some(true)));
    forked(|| {
        rename_and_check(
            "this is a really really long process name, followed by some more words",
            Some(false),
        )
    });
    forked(|| rename_and_check("1234567", Some(true)));
    forked(|| {
        rename_and_check("one", Some(true));
        // Longer than the name before, so without privileges there is no room.
        rename_and_check("more", None);
        rename_and_check("0", Some(true));
    });
}

#[test]
fn invoked_as_looks_at_the_filename() {
    assert!(invoked_as("/usr/bin/systemd-umount", "umount"));
    assert!(!invoked_as("/usr/umount/systemd", "umount"));
    assert!(!invoked_as("systemd", ""));
}
