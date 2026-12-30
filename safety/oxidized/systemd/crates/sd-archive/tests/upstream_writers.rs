//! libarchive's own tests of what writes 7z and ISO 9660, unchanged: `$LIBARCHIVE_WRITER_TESTS` is what `unit-tests/libarchive.nix`
//! builds, and `$LIBARCHIVE_TESTS` the directory of their sources. They run with libarchive alone, and with the functions of
//! `examples/libarchive_interface.rs` before it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What ours has
const TESTS: [&str; 16] = [
    "7zip",
    "7zip_basic_lzma1",
    "7zip_empty_archive",
    "7zip_empty_files",
    "7zip_large_lzma1",
    // These four try many options, whether they are there or not.
    "iso9660_duplicate_identifier_truncation",
    "iso9660_joliet_overflow",
    "iso9660_null_deref",
    "iso9660_underflow",
    "iso9660_empty",
    "iso9660_joliet_id",
    "iso9660_rockridge",
    "iso9660_rockridge_overflow",
    "iso9660_rr_moved_dir",
    "iso9660_rr_moved_notdir",
    "iso9660_symlink",
];

const OTHERS: [&str; 18] = [
    // Another compression than LZMA
    "7zip_basic_bzip2",
    "7zip_basic_copy",
    "7zip_basic_deflate",
    "7zip_basic_lzma2",
    "7zip_basic_ppmd",
    "7zip_basic_zstd",
    "7zip_large_bzip2",
    "7zip_large_copy",
    "7zip_large_deflate",
    "7zip_large_lzma2",
    "7zip_large_ppmd",
    "7zip_large_zstd",
    // Birth times and numbers of links, of which systemd says nothing
    "iso9660",
    // Options
    "iso9660_boot",
    "iso9660_boot_image_size_overflow",
    "iso9660_filename",
    "iso9660_zisofs",
    "iso9660_zisofs_overflow",
];

fn run(name: &str, preload: Option<&Path>) {
    let path =
        |name: &str| PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("no ${name}")));
    let mut c = Command::new("timeout");
    c.args(["60", "env", "--unset=LD_LIBRARY_PATH"]);
    c.args(preload.map(|p| format!("LD_PRELOAD={}", p.display())));
    // It fails if something is skipped.
    c.arg(path("LIBARCHIVE_WRITER_TESTS").join("bin/libarchive_test"));
    c.args(["-s", "-r"]).arg(path("LIBARCHIVE_TESTS"));
    c.arg(format!("test_write_format_{name}"));
    let output = c.stdin(Stdio::null()).output().unwrap();
    let text = [output.stdout, output.stderr].concat();
    let text = String::from_utf8_lossy(&text);
    assert!(
        output.status.success(),
        "{name} with {preload:?}: {}\n{text}",
        output.status
    );
}

/// All but the one that wants a private function
#[test]
#[ignore = "needs $LIBARCHIVE_WRITER_TESTS"]
fn libarchive() {
    for name in TESTS.iter().chain(&OTHERS) {
        run(name, None);
    }
}

#[test]
#[ignore = "needs $LIBARCHIVE_WRITER_TESTS"]
fn ours() {
    let exe = std::env::current_exe().unwrap();
    let library = "examples/liblibarchive_interface.so";
    let library = exe
        .ancestors()
        .map(|dir| dir.join(library))
        .find(|p| p.exists())
        .expect("no examples/liblibarchive_interface.so");
    for name in TESTS {
        run(name, Some(&library));
    }
}
