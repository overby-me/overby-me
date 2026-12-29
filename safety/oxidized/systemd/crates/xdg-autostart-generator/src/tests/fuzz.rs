//! Upstream's `fuzz-xdg-desktop.c`, see `fuzz-harness`.

use crate::xdg_autostart_service::*;
use fuzz_harness::{MemFile, Target};
use sd_basic::log::fuzz_setup_logging;
use sd_basic::tmpfile_util::mkdtemp_malloc;

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_xdg_desktop() {
    fuzz_setup_logging();
    let dir = mkdtemp_malloc(None).unwrap();
    Target::new("fuzz-xdg-desktop").run(|data| {
        let mut service = xdg_autostart_service_parse_desktop(&MemFile::new(data).path());
        "fuzz-xdg-desktop.service".clone_into(&mut service.name);
        let _ = xdg_autostart_service_generate_unit(&service, &dir);
        let _ = std::fs::remove_dir_all(format!("{dir}/xdg-desktop-autostart.target.wants"));
        let _ = std::fs::remove_file(format!("{dir}/{}", service.name));
    });
    std::fs::remove_dir_all(dir).unwrap();
}
