//! `src/fundamental/uki.c`: the sections of unified kernel images.

/// The sections that mean something to the stub, in the order in which it measures them.
pub const UNIFIED_SECTIONS: [&str; 15] = [
    ".linux", ".osrel", ".cmdline", ".initrd", ".ucode", ".splash", ".dtb", ".uname", ".sbat",
    ".pcrsig", ".pcrpkey", ".profile", ".dtbauto", ".hwids", ".efifw",
];

pub const UNIFIED_PROFILES_MAX: usize = 256;

pub fn unified_section_from_string(name: &str) -> Option<usize> {
    UNIFIED_SECTIONS.iter().position(|s| *s == name)
}

/// The signature is made for the result of the measurement, so it cannot be part of it.
pub fn unified_section_measure(section: usize) -> bool {
    UNIFIED_SECTIONS
        .get(section)
        .is_some_and(|s| *s != ".pcrsig")
}
