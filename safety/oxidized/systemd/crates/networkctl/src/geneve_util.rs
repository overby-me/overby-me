//! `src/shared/geneve-util.c`

/// The names of the kernel's `GENEVE_DF_*`.
pub fn geneve_df_to_string(df: u8) -> Option<&'static str> {
    const NAMES: [&str; 3] = ["unset", "set", "inherit"];
    NAMES.get(usize::from(df)).copied()
}
