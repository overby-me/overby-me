//! Upstream's `fuzz-hwdb.c`, see `fuzz-harness`.

use crate::Hwdb;
use fuzz_harness::{MemFile, Target};
use sd_basic::log::fuzz_setup_logging;

#[test]
#[ignore = "needs $FUZZ_CORPUS"]
fn fuzz_hwdb() {
    fuzz_setup_logging();
    Target::new("fuzz-hwdb").max_len(4 << 20).run(|data| {
        let file = MemFile::new(data);
        let Ok(mut hwdb) = Hwdb::new_from_path(&file.path()) else {
            return;
        };
        for modalias in [
            "pci:v00008086d00000A04",
            "usb:v1234p5678",
            "acpi:PNP0C0D:",
            "dmi:bvnLENOVO:bvrR0XYZ20W:bd02/01/2020:svnLENOVO:pnThinkPadX1:",
            "*",
        ] {
            let _ = hwdb.get(modalias, "ID_VENDOR");
            if hwdb.seek(modalias).is_ok() {
                while let Ok(Some(_)) = hwdb.enumerate() {}
            }
        }
    });
}
