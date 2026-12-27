//! The compression algorithms that are allowed for the transfer, in the order of preference.

use indexmap::IndexMap;
use sd_basic::conf_parser::ParseContext;
use sd_basic::extract_word::{ExtractFlags, extract_first_word};
use sd_basic::log::LOG_WARNING;
use sd_basic::parse_util::{parse_boolean, safe_atoi};
use sd_basic::{Result, log_syntax};
use sd_journal::compress::{
    Compression, DEFAULT_COMPRESSION, compression_from_string_harder, compression_supported,
};

/// From algorithm to level, -1 for the default one. `None` stands for "none at all".
pub type CompressionConfigs = IndexMap<Compression, i32>;

fn compression_config_put(configs: &mut CompressionConfigs, c: Compression, level: i32) {
    if !compression_supported(c) {
        return;
    }
    // If the compression algorithm is already specified, this updates the compression level.
    configs.insert(c, level);
    // 'none' disables all others, and any of these brings compression back.
    configs.retain(|other, _| (*other == Compression::None) == (c == Compression::None));
}

pub fn compression_configs_mangle(configs: &mut CompressionConfigs) {
    if configs.contains_key(&Compression::None) {
        // When compression is explicitly disabled, then free the list.
        configs.clear();
        return;
    }
    // When compression algorithms are explicitly specified, then honor the list.
    if !configs.is_empty() {
        return;
    }
    // If nothing specified, then list all supported algorithms with the default compression level.
    for c in [
        DEFAULT_COMPRESSION,
        Compression::Xz,
        Compression::Lz4,
        Compression::Zstd,
        Compression::Gzip,
        Compression::Bzip2,
    ] {
        compression_config_put(configs, c, -1);
    }
}

/// `ltype` tells whether a level may follow after a colon.
pub fn config_parse_compression(
    c: &ParseContext<'_>,
    configs: &mut CompressionConfigs,
) -> Result<bool> {
    if c.rvalue.is_empty() {
        // an empty string clears the previous assignments.
        configs.clear();
        return Ok(true);
    }

    if parse_boolean(c.rvalue) == Ok(false) {
        // 'no' disables compression. To indicate that, store 'none'.
        compression_config_put(configs, Compression::None, -1);
        return Ok(true);
    }

    let mut p = Some(c.rvalue);
    loop {
        let word = match extract_first_word(&mut p, None, ExtractFlags::empty()) {
            Ok(Some(w)) => w,
            Ok(None) => return Ok(true),
            Err(e) => return c.parse_error(e),
        };

        let (mut name, mut level) = (&word[..], -1);
        if c.ltype != 0
            && let Some((n, l)) = word.split_once(':')
        {
            name = n;
            level = match safe_atoi(l) {
                Ok(l) => l,
                Err(_) => {
                    log_syntax!(
                        c.at(),
                        LOG_WARNING,
                        "Compression level must be positive, ignoring: {l}"
                    );
                    continue;
                }
            };
        }

        match compression_from_string_harder(name)
            .filter(|c| *c != Compression::None && compression_supported(*c))
        {
            Some(algorithm) => compression_config_put(configs, algorithm, level),
            None => {
                log_syntax!(
                    c.at(),
                    LOG_WARNING,
                    "Compression algorithm '{name}' is not supported on the system, ignoring."
                );
            }
        }
    }
}
