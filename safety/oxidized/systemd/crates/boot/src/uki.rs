//! `src/fundamental/uki.c`: the sections of unified kernel images.

/// In the order in which they are measured into PCR 11, which must never change. As an index into [`UNIFIED_SECTIONS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnifiedSection {
    Linux,
    Osrel,
    Cmdline,
    Initrd,
    Ucode,
    Splash,
    Dtb,
    Uname,
    Sbat,
    /// Is not measured: it signs the expected result of the measurement.
    Pcrsig,
    Pcrpkey,
    Profile,
    Dtbauto,
    Hwids,
    Efifw,
}

impl UnifiedSection {
    pub const ALL: [Self; 15] = [
        Self::Linux,
        Self::Osrel,
        Self::Cmdline,
        Self::Initrd,
        Self::Ucode,
        Self::Splash,
        Self::Dtb,
        Self::Uname,
        Self::Sbat,
        Self::Pcrsig,
        Self::Pcrpkey,
        Self::Profile,
        Self::Dtbauto,
        Self::Hwids,
        Self::Efifw,
    ];

    pub fn name(self) -> &'static str {
        UNIFIED_SECTIONS[self as usize]
    }

    /// `unified_section_measure()`
    pub fn measure(self) -> bool {
        self != Self::Pcrsig
    }
}

pub const UNIFIED_SECTIONS: [&str; 15] = [
    ".linux", ".osrel", ".cmdline", ".initrd", ".ucode", ".splash", ".dtb", ".uname", ".sbat",
    ".pcrsig", ".pcrpkey", ".profile", ".dtbauto", ".hwids", ".efifw",
];

pub const UNIFIED_PROFILES_MAX: u32 = 256;
