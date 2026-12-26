use super::*;
use crate::errno::errno_is_fs_write_refused;

#[test]
fn values_can_be_read() {
    assert!(procfs_cpu_get_usage().unwrap() > 0);
    assert!(procfs_cpu_get_ticks().unwrap().idle > 0);
    let (total, used) = procfs_memory_get().unwrap();
    assert!(total > 0 && used > 0 && used <= total);
    assert!(procfs_memory_get_used().unwrap() > 0);
    assert!(procfs_tasks_get_current().unwrap() > 0);
}

#[test]
fn meminfo_values_have_a_unit() {
    assert_eq!(
        convert_meminfo_value_to_uint64_bytes("16316444 kB"),
        Ok(16316444 * 1024)
    );
    for s in ["", "kB", "1", "1 MB", "1 kB x"] {
        assert_eq!(
            convert_meminfo_value_to_uint64_bytes(s),
            Err(Errno::EINVAL),
            "{s}"
        );
    }
}

/// Lowers the limit by one and restores it, if we may.
#[test]
fn limit_of_tasks() {
    let pid_max = procfs_get_pid_max().unwrap();
    let limit = procfs_get_threads_max().unwrap().min(pid_max - 1);
    assert!(limit > 100);
    // This must work for everybody, since nothing changes.
    procfs_tasks_set_limit(limit).unwrap();
    match procfs_tasks_set_limit(limit - 1) {
        Err(e) if e == Errno::ENOENT || errno_is_fs_write_refused(e) => {
            eprintln!("skipped, cannot set the limit: {e}");
            return;
        }
        r => r.unwrap(),
    }
    for expected in [limit - 1, limit] {
        procfs_tasks_set_limit(expected).unwrap();
        // This one is never lowered.
        assert_eq!(procfs_get_pid_max(), Ok(pid_max));
        assert_eq!(procfs_get_threads_max(), Ok(expected));
    }
}
