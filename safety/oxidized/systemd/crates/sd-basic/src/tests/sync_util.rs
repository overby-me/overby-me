use super::*;
use crate::fd_util::{AT_FDCWD, borrow_fd};
use crate::rm_rf::RemoveOnDrop;
use crate::tmpfile_util::mkdtemp_open;

#[test]
fn files_directories_and_paths_can_be_synced() {
    let (dir, t) = mkdtemp_open(Some("/tmp/test-sync-util.XXXXXX"), OFlag::O_RDONLY).unwrap();
    let _cleanup = RemoveOnDrop(Some(t.clone()));
    let file = std::fs::File::create(format!("{t}/file")).unwrap();
    assert_eq!(fsync_full(file.as_fd()), Ok(()));
    assert_eq!(fsync_full(dir.as_fd()), Ok(()));
    let opath = open(format!("{t}/file").as_str(), OFlag::O_PATH, Mode::empty()).unwrap();
    assert_eq!(fsync_directory_of_file(opath.as_fd()), Ok(()));

    for path in ["file", ""] {
        assert_eq!(fsync_path_at(dir.as_fd(), path), Ok(()));
        assert_eq!(fsync_parent_at(dir.as_fd(), path), Ok(()));
        assert_eq!(fsync_path_and_parent_at(dir.as_fd(), path), Ok(()));
        assert_eq!(syncfs_path(dir.as_fd(), path), Ok(()));
    }
    assert_eq!(fsync_path_at(AT_FDCWD, &format!("{t}/file")), Ok(()));
    assert_eq!(fsync_path_at(dir.as_fd(), "missing"), Err(Errno::ENOENT));
    assert_eq!(
        fsync_path_at(dir.as_fd(), "file/below"),
        Err(Errno::ENOTDIR)
    );
}

/// Neither a device nor a pipe is something whose directory entry could be lost.
#[test]
fn only_files_have_a_directory_to_sync() {
    let null = std::fs::File::open("/dev/null").unwrap();
    assert_eq!(fsync_directory_of_file(null.as_fd()), Err(Errno::ENOTTY));
    let (pipe, _write) = nix::unistd::pipe().unwrap();
    assert_eq!(fsync_directory_of_file(pipe.as_fd()), Err(Errno::ENOTTY));
    // SAFETY: never open, only used to provoke the error.
    assert_eq!(
        fsync_directory_of_file(unsafe { borrow_fd(i32::MAX) }),
        Err(Errno::EBADF)
    );
}
