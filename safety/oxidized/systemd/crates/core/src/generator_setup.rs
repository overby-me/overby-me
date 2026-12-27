//! `src/core/generator-setup.c`: the directories generators write to.

use sd_basic::mkdir::mkdir_p_label;
use sd_basic::path_lookup::LookupPaths;
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::{Errno, Result};

pub fn lookup_paths_mkdir_generator(p: &LookupPaths) -> Result {
    let (Some(generator), Some(early), Some(late)) =
        (&p.generator, &p.generator_early, &p.generator_late)
    else {
        return Err(Errno::EINVAL);
    };
    // Go on after an error, and report the first one.
    let r = [generator, early, late].map(|d| mkdir_p_label(d, 0o755));
    r.into_iter().collect()
}

fn generators(p: &LookupPaths) -> impl Iterator<Item = &String> {
    [&p.generator, &p.generator_early, &p.generator_late]
        .into_iter()
        .flatten()
}

/// Removes those that are still empty.
pub fn lookup_paths_trim_generator(p: &LookupPaths) {
    for d in generators(p) {
        let _ = std::fs::remove_dir(d);
    }
}

pub fn lookup_paths_flush_generator(p: &LookupPaths) {
    for d in generators(p).chain(&p.temporary_dir) {
        let _ = rm_rf(d, RemoveFlags::ROOT | RemoveFlags::PHYSICAL);
    }
}
