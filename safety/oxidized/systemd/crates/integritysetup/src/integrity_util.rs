//! The options of a line in /etc/integritytab: `src/integritysetup/integrity-util.c`

use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::percent_util::parse_percent;
use sd_basic::time::{Usec, parse_sec};
use sd_basic::{Errno, Result, log_error_errno, log_warning};
use sd_shared::cryptsetup_util::{
    CRYPT_ACTIVATE_ALLOW_DISCARDS, CRYPT_ACTIVATE_NO_JOURNAL, CRYPT_ACTIVATE_NO_JOURNAL_BITMAP,
};
use sd_shared::log_error_synthetic;

sd_basic::string_table! {
    /// As in `integrity-algorithm=`
    pub enum IntegrityAlgorithm {
        Crc32 = "crc32",
        Crc32c = "crc32c",
        Xxhash64 = "xxhash64",
        Sha1 = "sha1",
        Sha256 = "sha256",
        HmacSha256 = "hmac-sha256",
        HmacSha512 = "hmac-sha512",
        PhmacSha256 = "phmac-sha256",
        PhmacSha512 = "phmac-sha512",
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IntegrityOptions {
    pub activate_flags: u32,
    pub percent: u32,
    pub commit_time: Usec,
    pub data_device: Option<String>,
    pub algorithm: Option<IntegrityAlgorithm>,
}

pub fn parse_integrity_options(options: &str) -> Result<IntegrityOptions> {
    let mut o = IntegrityOptions::default();
    let mut rest = Some(options);
    let flags = ExtractFlags::DONT_COALESCE_SEPARATORS | ExtractFlags::UNESCAPE_SEPARATORS;
    while let Some(word) = extract_first_word(&mut rest, Some(","), flags)
        .map_err(|e| log_error_errno!(e, "Failed to parse options"))?
    {
        if word == "allow-discards" {
            o.activate_flags |= CRYPT_ACTIVATE_ALLOW_DISCARDS;
            continue;
        }
        let (name, val) = word.split_once('=').unwrap_or_default();
        match name {
            "mode" => {
                let mode = match val {
                    "journal" => 0,
                    "bitmap" => CRYPT_ACTIVATE_NO_JOURNAL_BITMAP,
                    "direct" => CRYPT_ACTIVATE_NO_JOURNAL,
                    _ => {
                        log_warning!("Encountered unknown mode option '{val}', ignoring.");
                        continue;
                    }
                };
                o.activate_flags &= !(CRYPT_ACTIVATE_NO_JOURNAL | CRYPT_ACTIVATE_NO_JOURNAL_BITMAP);
                o.activate_flags |= mode;
            }
            "journal-watermark" => {
                o.percent = parse_percent(val).map_err(|e| {
                    log_error_synthetic!(
                        e,
                        "Failed to parse journal-watermark value or value out of range ({val})"
                    )
                })? as u32;
            }
            "journal-commit-time" => {
                o.commit_time = parse_sec(val).map_err(|e| {
                    log_error_synthetic!(e, "Failed to parse journal-commit-time value ({val})")
                })?;
            }
            "data-device" => o.data_device = Some(val.to_owned()),
            "integrity-algorithm" => {
                o.algorithm = Some(IntegrityAlgorithm::from_string(val).ok_or_else(|| {
                    log_error_synthetic!(Errno::EINVAL, "Unsupported integrity algorithm ({val})")
                })?);
            }
            _ => log_warning!("Encountered unknown option '{word}', ignoring."),
        }
    }
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options() {
        assert_eq!(parse_integrity_options(""), Ok(IntegrityOptions::default()));
        let o = parse_integrity_options(
            "allow-discards,mode=bitmap,journal-watermark=30%,journal-commit-time=1500ms,data-device=/dev/x,integrity-algorithm=phmac-sha512,foo,mode=foo",
        )
        .unwrap();
        assert_eq!(
            o,
            IntegrityOptions {
                activate_flags: CRYPT_ACTIVATE_ALLOW_DISCARDS | CRYPT_ACTIVATE_NO_JOURNAL_BITMAP,
                percent: 30,
                commit_time: 1_500_000,
                data_device: Some("/dev/x".into()),
                algorithm: Some(IntegrityAlgorithm::PhmacSha512),
            }
        );
        let flags = |s| parse_integrity_options(s).unwrap().activate_flags;
        assert_eq!(flags("mode=bitmap,mode=direct"), CRYPT_ACTIVATE_NO_JOURNAL);
        assert_eq!(flags("mode=direct,mode=journal"), 0);
        for s in [
            "journal-watermark=101%",
            "journal-watermark=30",
            "journal-commit-time=x",
            "integrity-algorithm=md5",
        ] {
            assert!(parse_integrity_options(s).is_err(), "{s}");
        }
    }
}
