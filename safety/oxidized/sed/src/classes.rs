//! `[[:alpha:]]` and the like for all letters, not only those of ASCII, which is what they mean to the crate `regex`.
//! The ports of grep, sed and awk have the same copy of this file.

/// Writes the classes in a pattern for `regex` as properties of Unicode.
pub fn with_unicode_classes(pattern: &str) -> String {
    const CLASSES: [(&str, &str); 8] = [
        ("[:alpha:]", r"\p{Alphabetic}"),
        ("[:alnum:]", r"\p{Alphabetic}\p{Nd}"),
        ("[:upper:]", r"\p{Uppercase}"),
        ("[:lower:]", r"\p{Lowercase}"),
        ("[:space:]", r"\s"),
        ("[:punct:]", r"[:punct:]\p{P}\p{S}"),
        ("[:print:]", r"[:print:]\p{L}\p{M}\p{N}\p{P}\p{S}\p{Zs}"),
        ("[:graph:]", r"[:graph:]\p{L}\p{M}\p{N}\p{P}\p{S}"),
    ];
    if !pattern.contains("[:") {
        return pattern.to_string();
    }
    CLASSES
        .iter()
        .fold(pattern.to_string(), |pattern, (name, properties)| {
            pattern.replace(name, properties)
        })
}
