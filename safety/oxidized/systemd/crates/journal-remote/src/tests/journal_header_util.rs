//! `test-journal-header-util.c`

use sd_journal::compress::{Compression, compression_supported, compression_to_string};

use super::*;
use crate::journal_compression_util::{
    CompressionConfigs, compression_configs_mangle, config_parse_compression,
};

fn context(rvalue: &str) -> ParseContext<'_> {
    ParseContext {
        unit: Some("test"),
        filename: "test.conf",
        line: 1,
        section: Some("Upload"),
        section_line: 1,
        lvalue: "Compression",
        ltype: 0,
        rvalue,
    }
}

#[test]
fn header_put_checks_and_collects() {
    let mut headers = Headers::new();
    assert_eq!(header_put(&mut headers, "NewName", "Val"), Ok(true));
    assert_eq!(header_put(&mut headers, "Name", "FirstName"), Ok(true));
    assert_eq!(header_put(&mut headers, "Name", "Override"), Ok(true));
    assert_eq!(header_put(&mut headers, "Name", "FirstName"), Ok(false));
    assert_eq!(
        header_put(&mut headers, "InvalidN@me", "test"),
        Err(Errno::EINVAL)
    );
    assert_eq!(header_put(&mut headers, "Name", ""), Ok(true));
    assert_eq!(header_put(&mut headers, "", "Value"), Err(Errno::EINVAL));
    assert_eq!(headers["Name"], ["FirstName", "Override", ""]);
}

#[test]
fn compression_none_then_algorithm() {
    let algorithm = Compression::Xz;
    assert!(compression_supported(algorithm));
    let mut configs = CompressionConfigs::new();

    assert_eq!(
        config_parse_compression(&context("no"), &mut configs),
        Ok(true)
    );
    assert!(configs.contains_key(&Compression::None));

    let name = compression_to_string(algorithm).unwrap();
    assert_eq!(
        config_parse_compression(&context(name), &mut configs),
        Ok(true)
    );
    assert!(!configs.contains_key(&Compression::None));
    assert!(configs.contains_key(&algorithm));

    compression_configs_mangle(&mut configs);
    assert_eq!(configs.keys().collect::<Vec<_>>(), [&algorithm]);
}

#[test]
fn compression_levels_and_defaults() {
    let mut configs = CompressionConfigs::new();
    let with_level = |s| ParseContext {
        ltype: 1,
        ..context(s)
    };
    config_parse_compression(&with_level("zstd:3 nosuch xz:x lz4 zstd:5"), &mut configs).unwrap();
    assert_eq!(
        configs.iter().collect::<Vec<_>>(),
        [(&Compression::Zstd, &5), (&Compression::Lz4, &-1)]
    );
    // Without levels the colon is a part of the name.
    config_parse_compression(&context("xz:3"), &mut configs).unwrap();
    assert_eq!(configs.len(), 2);

    config_parse_compression(&context(""), &mut configs).unwrap();
    assert!(configs.is_empty());
    compression_configs_mangle(&mut configs);
    let names: Vec<_> = configs
        .keys()
        .filter_map(|c| compression_to_string(*c))
        .collect();
    assert_eq!(names, ["zstd", "xz", "lz4", "gzip", "bzip2"]);

    config_parse_compression(&context("no"), &mut configs).unwrap();
    compression_configs_mangle(&mut configs);
    assert!(configs.is_empty());
}

#[test]
fn headers_in_configuration() {
    let mut headers = Headers::new();
    for line in [
        r"Name: value",
        r"Name:\x41",
        r" X-Y :  a: b ",
        "no separator",
        "Bad Name: x",
        r"A: \q",
    ] {
        config_parse_header(&context(line), &mut headers).unwrap();
    }
    assert_eq!(headers["Name"], ["value", "A"]);
    assert_eq!(headers["X-Y"], ["a: b "]);
    assert_eq!(headers.len(), 2);
    config_parse_header(&context(""), &mut headers).unwrap();
    assert!(headers.is_empty());
}
