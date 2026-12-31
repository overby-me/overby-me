//! Mapping between input filenames and the corresponding output filenames
//! for the various compressed formats xz understands.

use std::path::{Path, PathBuf};

use crate::names;
use crate::options::Format;

/// Returns the canonical suffix for the format, or `None` if the
/// format has no fixed suffix (raw mode requires an explicit
/// `--suffix=`; lzip is decode-only here).
pub fn suffix_for_format(format: Format) -> Option<&'static str> {
    match format {
        Format::Xz | Format::Auto => Some(".xz"),
        Format::Lzma => Some(".lzma"),
        Format::Lzip => Some(".lz"),
        Format::Raw => None,
    }
}

/// The name without the suffix. There has to be something else.
fn strip<'a>(name: &'a str, suffix: &str) -> Option<&'a str> {
    let is_name = |stem: &&str| !stem.is_empty() && !stem.ends_with('/');
    name.strip_suffix(suffix).filter(is_name)
}

/// The suffix of a file that is compressed already, by its name.
pub fn suffix_of_compressed<'a>(
    input: &Path,
    format: Format,
    custom_suffix: Option<&'a str>,
) -> Option<&'a str> {
    let suffixes: &[&'static str] = match format {
        Format::Xz | Format::Auto => &[".xz", ".txz"],
        Format::Lzma => &[".lzma", ".tlz"],
        Format::Lzip | Format::Raw => &[],
    };
    let name = names::from_os(input);
    let mut all = suffixes.iter().copied().chain(custom_suffix);
    all.find(|suffix| strip(&name, suffix).is_some())
}

/// The name of the compressed file. A custom suffix takes the place of the usual one.
pub fn output_path_compress(
    input: &Path,
    format: Format,
    custom_suffix: Option<&str>,
) -> Option<PathBuf> {
    let suffix = custom_suffix.or_else(|| suffix_for_format(format))?;
    Some(names::to_path(&(names::from_os(input) + suffix)))
}

/// The name of what is in a compressed file, if its suffix is known.
pub fn output_path_decompress(
    input: &Path,
    format: Format,
    custom_suffix: Option<&str>,
) -> Option<PathBuf> {
    let name = names::from_os(input);
    let known = [
        (".xz", ""),
        (".txz", ".tar"),
        (".lzma", ""),
        (".tlz", ".tar"),
        (".lz", ""),
    ];
    let known = known.iter().filter(|_| format != Format::Raw).copied();
    let custom = custom_suffix.map(|suffix| (suffix, ""));
    known.chain(custom).find_map(|(suffix, end)| {
        let stem = strip(&name, suffix)?;
        Some(names::to_path(&format!("{stem}{end}")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compress_xz_suffix() {
        assert_eq!(
            output_path_compress(Path::new("foo"), Format::Xz, None),
            Some(PathBuf::from("foo.xz"))
        );
    }

    #[test]
    fn compress_lzma_suffix() {
        assert_eq!(
            output_path_compress(Path::new("foo"), Format::Lzma, None),
            Some(PathBuf::from("foo.lzma"))
        );
    }

    #[test]
    fn compress_custom_suffix_overrides_default() {
        assert_eq!(
            output_path_compress(Path::new("foo"), Format::Xz, Some(".bar")),
            Some(PathBuf::from("foo.bar"))
        );
    }

    #[test]
    fn compress_raw_without_suffix_returns_none() {
        assert_eq!(
            output_path_compress(Path::new("foo"), Format::Raw, None),
            None
        );
    }

    #[test]
    fn compress_raw_with_custom_suffix() {
        assert_eq!(
            output_path_compress(Path::new("foo"), Format::Raw, Some(".foo")),
            Some(PathBuf::from("foo.foo"))
        );
    }

    #[test]
    fn decompress_strips_xz() {
        assert_eq!(
            output_path_decompress(Path::new("foo.xz"), Format::Auto, None),
            Some(PathBuf::from("foo"))
        );
    }

    #[test]
    fn decompress_strips_lzma() {
        assert_eq!(
            output_path_decompress(Path::new("foo.lzma"), Format::Auto, None),
            Some(PathBuf::from("foo"))
        );
    }

    #[test]
    fn decompress_strips_lz() {
        assert_eq!(
            output_path_decompress(Path::new("foo.lz"), Format::Auto, None),
            Some(PathBuf::from("foo"))
        );
    }

    #[test]
    fn decompress_rewrites_txz_to_tar() {
        assert_eq!(
            output_path_decompress(Path::new("bar.txz"), Format::Auto, None),
            Some(PathBuf::from("bar.tar"))
        );
    }

    #[test]
    fn decompress_rewrites_tlz_to_tar() {
        assert_eq!(
            output_path_decompress(Path::new("bar.tlz"), Format::Auto, None),
            Some(PathBuf::from("bar.tar"))
        );
    }

    #[test]
    fn decompress_unknown_returns_none() {
        assert_eq!(
            output_path_decompress(Path::new("foo.bin"), Format::Auto, None),
            None
        );
    }

    #[test]
    fn decompress_with_custom_suffix() {
        assert_eq!(
            output_path_decompress(Path::new("foo.bar"), Format::Auto, Some(".bar")),
            Some(PathBuf::from("foo"))
        );
        // Standard suffixes are NOT recognised when a custom one is set.
        assert_eq!(
            output_path_decompress(Path::new("foo.xz"), Format::Auto, Some(".bar")),
            Some(PathBuf::from("foo"))
        );
    }

    #[test]
    fn knows_what_is_compressed_already() {
        let suffix = |name| suffix_of_compressed(Path::new(name), Format::Xz, Some(".foo"));
        assert_eq!(suffix("a.xz"), Some(".xz"));
        assert_eq!(suffix("a.txz"), Some(".txz"));
        assert_eq!(suffix("a.foo"), Some(".foo"));
        // Of the other format, no suffix, and nothing but the suffix.
        assert_eq!(suffix("a.lzma"), None);
        assert_eq!(suffix("a"), None);
        assert_eq!(suffix("dir/.xz"), None);
    }

    #[test]
    fn keeps_names_that_are_not_utf8() {
        let name = names::to_path(&names::decode(b"n\xe9"));
        let compressed = output_path_compress(&name, Format::Xz, None).unwrap();
        assert_eq!(names::encode(&names::from_os(&compressed)), b"n\xe9.xz");
        assert_eq!(
            output_path_decompress(&compressed, Format::Auto, None),
            Some(name)
        );
    }
}
