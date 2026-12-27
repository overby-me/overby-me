use std::fs::{create_dir, read, read_dir, write};
use std::os::unix::fs::{PermissionsExt, symlink};

use sd_basic::sha256::sha256_direct;
use sd_basic::tmpfile_util::mkdtemp_malloc;

use super::*;

#[test]
fn replace_directory() {
    let dir = mkdtemp_malloc(None).unwrap();
    let source = format!("{dir}/source");
    create_dir(&source).unwrap();
    write(format!("{source}/avatar"), "picture").unwrap();
    write(format!("{source}/changed"), "new").unwrap();
    write(format!("{source}/unknown"), "x").unwrap();
    write(format!("{source}/.hidden"), "x").unwrap();
    create_dir(format!("{source}/directory")).unwrap();

    let manifest: Manifest = [
        ("avatar", sha256_direct("picture")),
        ("changed", sha256_direct("old")),
        (".hidden", sha256_direct("x")),
        ("directory", sha256_direct("")),
    ]
    .into_iter()
    .map(|(name, hash)| (name.to_owned(), hash))
    .collect();

    let base = open(
        dir.as_str(),
        OFlag::O_RDONLY | OFlag::O_DIRECTORY,
        Mode::empty(),
    )
    .unwrap();
    // To chown() this means no change, which is all that is permitted here.
    let uid = uid_t::MAX;
    let replace = |from: &str| {
        replace_blob_at(
            base.as_fd(),
            from,
            base.as_fd(),
            "target",
            &manifest,
            0o700,
            uid,
        )
    };

    // Nothing happens without a source.
    assert_eq!(replace("missing"), Ok(()));
    assert!(!std::fs::exists(format!("{dir}/target")).unwrap());

    assert_eq!(replace("source"), Ok(()));
    let names: Vec<_> = read_dir(format!("{dir}/target"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["avatar"]);
    assert_eq!(read(format!("{dir}/target/avatar")).unwrap(), b"picture");
    let mode = |p: &str| {
        std::fs::metadata(format!("{dir}/{p}"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777
    };
    assert_eq!((mode("target"), mode("target/avatar")), (0o700, 0o644));

    // An existing directory is replaced as a whole.
    write(format!("{dir}/target/leftover"), "x").unwrap();
    assert_eq!(replace("source"), Ok(()));
    assert!(!std::fs::exists(format!("{dir}/target/leftover")).unwrap());

    // A symlink is refused, and nothing is left behind.
    symlink("avatar", format!("{source}/link")).unwrap();
    assert_eq!(replace("source"), Err(Errno::ELOOP));
    assert_eq!(read_dir(&dir).unwrap().count(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn size_limit() {
    let dir = mkdtemp_malloc(None).unwrap();
    let base = open(
        dir.as_str(),
        OFlag::O_RDONLY | OFlag::O_DIRECTORY,
        Mode::empty(),
    )
    .unwrap();
    write(format!("{dir}/source"), "1234").unwrap();
    let source = open(
        format!("{dir}/source").as_str(),
        OFlag::O_RDONLY,
        Mode::empty(),
    )
    .unwrap();
    let manifest: Manifest = [("blob".to_owned(), sha256_direct("1234"))].into();
    let mut total_size = BLOB_DIR_MAX_SIZE - 3;
    let r = copy_one_blob(
        source.as_fd(),
        base.as_fd(),
        "blob",
        &mut total_size,
        0,
        &manifest,
    );
    assert_eq!(r, Err(Errno::EFBIG));
    assert_eq!(total_size, BLOB_DIR_MAX_SIZE + 1);
    std::fs::remove_dir_all(dir).unwrap();
}
