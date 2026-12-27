//! The names of the kinds of compression and how to recognize them, from `src/basic/compress.c`. The
//! compression itself is in `sd_journal::compress` and `sd_shared::compressor`.

string_table! {
    /// The names are those importd uses, the variants have the numbers that the journal stores.
    pub enum Compression {
        None = "uncompressed",
        Xz = "xz",
        Lz4 = "lz4",
        Zstd = "zstd",
        Gzip = "gzip",
        Bzip2 = "bzip2",
    }
}

/// Of the pipe, and so of what is read at once.
pub const COMPRESS_PIPE_BUFFER_SIZE: usize = 128 * 1024;

const EXTENSIONS: [&str; Compression::COUNT] = ["", ".xz", ".lz4", ".zst", ".gz", ".bz2"];
const UPPERCASE: [&str; Compression::COUNT] = ["NONE", "XZ", "LZ4", "ZSTD", "GZIP", "BZIP2"];

fn from_table(table: &[&str], s: &str) -> Option<Compression> {
    table
        .iter()
        .position(|e| *e == s)
        .map(|i| Compression::ALL[i])
}

pub fn compression_uppercase_to_string(c: Compression) -> &'static str {
    UPPERCASE[c as usize]
}

pub fn compression_uppercase_from_string(s: &str) -> Option<Compression> {
    from_table(&UPPERCASE, s)
}

/// With the dot.
pub fn compression_extension_to_string(c: Compression) -> &'static str {
    EXTENSIONS[c as usize]
}

pub fn compression_extension_from_string(s: &str) -> Option<Compression> {
    from_table(&EXTENSIONS, s)
}

/// In lower or in upper case, but not mixed.
pub fn compression_from_string_harder(s: &str) -> Option<Compression> {
    Compression::from_string(s).or_else(|| compression_uppercase_from_string(s))
}

pub fn compression_from_filename(filename: &str) -> Compression {
    filename
        .rfind('.')
        .and_then(|i| compression_extension_from_string(&filename[i..]))
        .unwrap_or(Compression::None)
}

pub fn compression_detect_from_magic(data: &[u8]) -> Option<Compression> {
    [
        (Compression::Gzip, &b"\x1f\x8b"[..]),
        (Compression::Xz, b"\xfd7zXZ\0"),
        (Compression::Zstd, b"\x28\xb5\x2f\xfd"),
        (Compression::Lz4, b"\x04\x22\x4d\x18"),
        (Compression::Bzip2, b"BZh"),
    ]
    .into_iter()
    .find(|(_, magic)| data.starts_with(magic))
    .map(|(c, _)| c)
}

#[cfg(test)]
#[path = "tests/compress.rs"]
mod tests;
