//! `src/test/test-parse-argument.c`, without `parse_signal_argument()`, which is in sd-bus-shared

use super::*;

#[test]
fn json_argument() {
    assert_eq!(parse_json_argument("help"), Ok(None));
    assert_eq!(parse_json_argument("off"), Ok(Some(FormatFlags::OFF)));
    assert_eq!(parse_json_argument("of"), Err(Errno::EINVAL));
}

#[test]
fn path_argument() {
    let path = parse_path_argument("help", false).unwrap().unwrap();
    assert!(path.starts_with('/') && path.ends_with("/help"), "{path}");
    assert_eq!(parse_path_argument("/", false), Ok(Some("/".to_owned())));
    assert_eq!(parse_path_argument("/", true), Ok(None));
    assert_eq!(parse_path_argument("", false), Ok(None));
}

#[test]
fn background_argument() {
    for good in ["", "42", "48;5;219", "48;2;3;141;59"] {
        assert_eq!(parse_background_argument(good).as_deref(), Ok(good));
    }
    for bad in ["42;", ";42", "4;;2", "4a2"] {
        assert_eq!(parse_background_argument(bad), Err(Errno::EINVAL), "{bad}");
    }
}
