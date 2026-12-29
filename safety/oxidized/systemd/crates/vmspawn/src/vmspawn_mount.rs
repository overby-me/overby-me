//! `src/vmspawn/vmspawn-mount.c`: `--bind=` and `--bind-ro=`

use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::path_util::{path_is_absolute, path_is_safe, path_make_absolute_cwd};
use sd_basic::stat_util::is_dir;
use sd_basic::user_util::UID_INVALID;
use sd_basic::{Errno, Result};

#[derive(Debug)]
pub struct RuntimeMount {
    pub read_only: bool,
    pub source: String,
    /// `UID_INVALID` if nobody is mapped to somebody else.
    pub source_uid: libc::uid_t,
    pub target: String,
    pub target_uid: libc::uid_t,
}

pub fn runtime_mount_parse(ctx: &mut Vec<RuntimeMount>, s: &str, read_only: bool) -> Result {
    let mut p = Some(s);
    let source_rel = extract_first_word(&mut p, Some(":"), ExtractFlags::DONT_COALESCE_SEPARATORS)?
        .filter(|s| !s.is_empty())
        .ok_or(Errno::EINVAL)?;
    let source = path_make_absolute_cwd(&source_rel)?;
    // virtiofsd cannot do anything else.
    if !is_dir(&source, true)? {
        return Err(Errno::ENOTDIR);
    }
    let target = p.map_or(source_rel, str::to_owned);
    if !path_is_absolute(&target) || !path_is_safe(&target) {
        return Err(Errno::EINVAL);
    }
    ctx.push(RuntimeMount {
        read_only,
        source,
        source_uid: UID_INVALID,
        target,
        target_uid: UID_INVALID,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // test-vmspawn-mount.c

    #[test]
    fn test_runtime_mount_parse() {
        let mut ctx = Vec::new();
        runtime_mount_parse(&mut ctx, "/:/run/x", false).unwrap();
        assert_eq!(ctx.len(), 1);
        assert_eq!(ctx[0].source, "/");
        assert_eq!(ctx[0].target, "/run/x");
        assert!(!ctx[0].read_only);

        runtime_mount_parse(&mut ctx, "/usr", true).unwrap();
        assert_eq!(ctx.len(), 2);
        assert_eq!(ctx[1].source, "/usr");
        assert_eq!(ctx[1].target, "/usr");
        assert!(ctx[1].read_only);

        for bad in [
            "/:run/x",
            "/:/run/x/../../srv",
            "/:/run/x/..",
            "/:/../srv",
            "/usr/../usr",
        ] {
            assert_eq!(
                runtime_mount_parse(&mut ctx, bad, false),
                Err(Errno::EINVAL),
                "{bad}"
            );
        }
        assert_eq!(ctx.len(), 2);
    }
}
