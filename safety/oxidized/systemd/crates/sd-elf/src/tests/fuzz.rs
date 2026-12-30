//! Damaged core files, see `fuzz-harness`.

use fuzz_harness::Target;
use sd_basic::log::fuzz_setup_logging;

use super::*;

#[test]
#[ignore = "takes long"]
fn fuzz_core_file() {
    fuzz_setup_logging();
    Target::without_corpus("fuzz-core-file")
        .seeds(tests::seeds())
        .run(|data| {
            let Some(elf) = Elf::parse(data) else {
                return;
            };
            elf.build_id();
            // Nothing that the file names is opened: there is no such root.
            let places = Places {
                root: Some("/there/is/none".into()),
                ..Places::default()
            };
            let program = Program::new(elf, None, places);
            for thread in program.core.threads().take(64) {
                for frame in program.frames(&thread).take(64) {
                    if let Some(module) = program.module(frame.call()) {
                        program.function(module, frame.call());
                        program.build_id(module);
                    }
                }
            }
        });
}
