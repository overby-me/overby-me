//! `src/analyze/analyze-verify.c`

use nix::fcntl::OFlag;
use sd_basic::copy::{CopyFlags, copy_file};
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::path_util::{path_extract_filename, path_join};
use sd_basic::rm_rf::{RemoveFlags, rm_rf};
use sd_basic::tmpfile_util::mkdtemp_malloc;
use sd_basic::{Result, log_error_errno};

use crate::analyze::Args;
use crate::analyze_verify_util::verify_units;

/// An argument "file:name" asks for a copy of the file with that name.
fn process_aliases(argv: &[String], tempdir: &str) -> Result<Vec<String>> {
    let mut filenames = Vec::new();
    for filename in argv {
        let mut parse_arg = Some(filename.as_str());
        let flags = ExtractFlags::DONT_COALESCE_SEPARATORS | ExtractFlags::RETAIN_ESCAPE;
        let src = extract_first_word(&mut parse_arg, Some(":"), flags)?;
        let (Some(src), Some(alias)) = (&src, parse_arg) else {
            filenames.extend(src);
            continue;
        };
        let dst = path_join(&[tempdir, &path_extract_filename(alias)?]);
        copy_file(src, &dst, OFlag::empty(), 0o644, CopyFlags::empty())?;
        filenames.push(dst);
    }
    Ok(filenames)
}

pub fn verb_verify(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    let tempdir = mkdtemp_malloc(Some("/tmp/systemd-analyze-XXXXXX"))
        .map_err(|e| log_error_errno!(e, "Failed to setup working directory"))?;
    let r = process_aliases(&argv[1..], &tempdir)
        .map_err(|e| log_error_errno!(e, "Couldn't process aliases"))
        .and_then(|filenames| verify_units(&filenames, args));
    let _ = rm_rf(&tempdir, RemoveFlags::ROOT | RemoveFlags::PHYSICAL);
    r.map(|()| 0)
}
