//! `src/import/test-tar.c`, to compare with upstream's program of that name: `test-tar -c OUTPUT TREE` or `test-tar -x INPUT TREE`.

use std::fs::File;
use std::os::fd::AsFd;

use sd_basic::log::{LOG_DEBUG, log_set_max_level};
use sd_shared::tar_util::{TarFlags, setlocale_from_environment, tar_c, tar_x};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [mode, archive, tree] = args.as_slice() else {
        eprintln!("test-tar -c OUTPUT TREE | -x INPUT TREE");
        std::process::exit(2);
    };
    log_set_max_level(LOG_DEBUG);
    // Unlike upstream's
    if std::env::var_os("TEST_TAR_LOCALE").is_some() {
        setlocale_from_environment();
    }
    let flags = TarFlags::SELINUX;
    let r = if mode == "-c" {
        let archive_fd = File::create(archive).unwrap();
        let tree = File::open(tree).unwrap();
        tar_c(tree.as_fd(), archive_fd.as_fd(), Some(archive), None, flags)
    } else {
        let archive = File::open(archive).unwrap();
        let _ = std::fs::create_dir(tree);
        let tree = File::open(tree).unwrap();
        tar_x(archive.as_fd(), tree.as_fd(), flags)
    };
    if let Err(e) = r {
        eprintln!("tar {mode} failed: {}", sd_basic::errno::strerror(e));
        std::process::exit(1);
    }
}
