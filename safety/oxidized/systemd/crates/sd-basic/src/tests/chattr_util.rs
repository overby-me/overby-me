use super::*;
use helpers::TempDir;

#[path = "fs_helpers.rs"]
mod helpers;

#[test]
fn attributes_can_be_set_and_read() {
    let t = TempDir::at(Some("/var/tmp/test-chattr-XXXXXX"));
    std::fs::write(t.p("/file"), "").unwrap();
    let old = match read_attr_at(t.fd(), "file") {
        Err(Errno::ENOTTY | Errno::EOPNOTSUPP) => {
            eprintln!("skipped, /var/tmp does not support file attributes");
            return;
        }
        r => r.unwrap(),
    };
    assert_eq!(
        chattr_at(t.fd(), "file", FS_NODUMP_FL, FS_NODUMP_FL),
        Ok(true)
    );
    assert_eq!(read_attr_at(t.fd(), "file"), Ok(old | FS_NODUMP_FL));
    // Only what is in the mask matters.
    assert_eq!(
        chattr_path(&t.p("/file"), FS_NODUMP_FL | FS_NOATIME_FL, FS_NODUMP_FL),
        Ok(false)
    );
    let r = chattr_full(t.fd(), "file", 0, FS_NODUMP_FL, ChattrApplyFlags::empty()).unwrap();
    assert_eq!(
        r,
        Chattr {
            changed: true,
            previous: old | FS_NODUMP_FL,
            fin: old
        }
    );
}

/// The same ioctl means something else to a driver.
#[test]
fn only_files_and_directories_have_attributes() {
    assert_eq!(chattr_path("/dev/null", 0, 0), Err(Errno::ENOTTY));
    assert_eq!(read_attr_at(AT_FDCWD, "/dev/null"), Err(Errno::ENOTTY));
}
