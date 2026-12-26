use super::*;
use crate::rm_rf::RemoveOnDrop;
use crate::tmpfile_util::mkdtemp_malloc;

#[test]
fn entries_know_their_type() {
    let t = mkdtemp_malloc(Some("/tmp/test-dirent-util.XXXXXX")).unwrap();
    let _cleanup = RemoveOnDrop(Some(t.clone()));
    std::fs::write(format!("{t}/file"), "").unwrap();
    std::fs::create_dir(format!("{t}/dir")).unwrap();
    std::os::unix::fs::symlink("file", format!("{t}/link")).unwrap();
    std::fs::write(format!("{t}/.hidden"), "").unwrap();
    std::fs::write(format!("{t}/backup~"), "").unwrap();

    let open = || {
        Dir::open(
            t.as_str(),
            nix::fcntl::OFlag::O_DIRECTORY,
            nix::sys::stat::Mode::empty(),
        )
        .unwrap()
    };
    let mut dir = open();
    let mut entries = read_entries_no_type(&mut dir).unwrap();
    for de in &mut entries {
        de.kind = libc::DT_UNKNOWN;
        de.ensure_type(dir.as_fd()).unwrap();
        let expected = match de.name().unwrap() {
            "." | ".." | "dir" => libc::DT_DIR,
            "link" => libc::DT_LNK,
            _ => libc::DT_REG,
        };
        assert_eq!(de.kind, expected, "{:?}", de.name);
    }

    let mut all: Vec<_> = read_entries_all(&mut open()).unwrap();
    all.retain(|de| !de.is_dot_or_dot_dot());
    assert_eq!(all.len(), 5);
    let mut visible: Vec<_> = read_entries(&mut open())
        .unwrap()
        .iter()
        .map(|de| de.name().unwrap().to_owned())
        .collect();
    visible.sort();
    assert_eq!(visible, ["dir", "file", "link"]);
}

#[test]
fn types_follow_from_the_mode() {
    assert_eq!(mode_to_dirent_type(libc::S_IFREG | 0o644), libc::DT_REG);
    assert_eq!(mode_to_dirent_type(libc::S_IFSOCK), libc::DT_SOCK);
    assert_eq!(mode_to_dirent_type(libc::S_IFBLK), libc::DT_BLK);
}

fn dirent(name: &str, kind: u8) -> Dirent {
    Dirent {
        name: CString::new(name).unwrap(),
        ino: 1,
        kind,
    }
}

#[test]
fn hidden_files_and_backups_are_no_files() {
    for (name, kind, is_file) in [
        ("test.txt", libc::DT_REG, true),
        ("test_link", libc::DT_LNK, true),
        ("test_unknown", libc::DT_UNKNOWN, true),
        ("test_chr", libc::DT_CHR, false),
        (".hidden_file", libc::DT_REG, false),
        ("test.bak", libc::DT_REG, false),
        ("test~", libc::DT_REG, false),
    ] {
        assert_eq!(dirent(name, kind).is_file(), is_file, "{name}");
    }
}

#[test]
fn suffixes_are_compared_literally() {
    for (name, kind, suffix, expected) in [
        ("test.txt", libc::DT_REG, None, true),
        ("test.txt", libc::DT_REG, Some("txt"), true),
        ("test.txt", libc::DT_REG, Some("svg"), false),
        ("test_link", libc::DT_LNK, Some("link"), true),
        ("test_link", libc::DT_LNK, Some("pdf"), false),
        ("test_unknown", libc::DT_UNKNOWN, Some("unknown"), true),
        ("test_unknown", libc::DT_UNKNOWN, Some("yes"), false),
        ("test_chr", libc::DT_CHR, None, false),
        (".hidden_file", libc::DT_REG, None, false),
        ("..dotdot", libc::DT_REG, None, false),
    ] {
        assert_eq!(
            dirent(name, kind).is_file_with_suffix(suffix),
            expected,
            "{name} {suffix:?}"
        );
    }
}
