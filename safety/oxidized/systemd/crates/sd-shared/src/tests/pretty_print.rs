//! `src/test/test-pretty-print.c` and `src/test/test-progress-bar.c`. `draw_cylon()` is in the crate of PID 1.

use super::*;
use sd_basic::tmpfile_util::mkdtemp_malloc;

/// What it looks like depends on where the tests run, so this only says that the text is in there.
#[test]
fn links() {
    let url = "https://www.freedesktop.org/wiki/Software/systemd";
    let link = terminal_urlify(url, "systemd homepage");
    assert!(link.contains("systemd homepage") && !link.contains(url) || link.contains(ANSI_OSC));
    assert_eq!(
        terminal_urlify("https://example.com/\u{e4}", ""),
        "https://example.com/\u{e4}"
    );

    let link = terminal_urlify_path("/etc/fstab", Some("this link to your /etc/fstab")).unwrap();
    assert!(link.contains("this link to your /etc/fstab"));
    assert_eq!(terminal_urlify_path("", None), Err(Errno::EINVAL));
}

#[test]
fn files() {
    let none = CatFlags::empty();
    assert_eq!(
        cat_files(Some("/no/such/file"), &[], none),
        Err(Errno::ENOENT)
    );
    assert_eq!(cat_files(None, &[], none), Ok(()));

    let dir = mkdtemp_malloc(None).unwrap();
    let file = format!("{dir}/fstab");
    std::fs::write(&file, "# comment\n[Section]\nA=1 \\\n2\n").unwrap();
    assert_eq!(
        cat_files(Some(&file), &[file.clone(), file.clone()], none),
        Ok(())
    );
    // Of the first failure
    let missing = format!("{dir}/missing");
    assert_eq!(
        cat_files(Some(&file), &[missing, file.clone()], none),
        Err(Errno::ENOENT)
    );

    let masked = format!("{dir}/masked.conf");
    std::os::unix::fs::symlink("/dev/null", &masked).unwrap();
    assert_eq!(cat_files(Some(&masked), &[], none), Ok(()));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn separator() {
    print_separator();
}

#[test]
fn progress_bars() {
    draw_progress_bar(Some("test:"), 0.0);
    for i in 0..=200 {
        let percentage = f64::from(i) / 2.0;
        let bar = progress_bar(Some("test:"), percentage);
        assert!(
            bar.starts_with("\rtest: ") && bar.ends_with('\r'),
            "{bar:?}"
        );
        assert!(bar.contains(&format!("{percentage:3.0}%")), "{bar:?}");
    }
    // Nothing that has to be drawn is outside of the bar.
    for percentage in [-1.0, 101.0, f64::NAN, f64::INFINITY] {
        progress_bar(None, percentage);
    }
    clear_progress_bar(Some("test:"));
}
