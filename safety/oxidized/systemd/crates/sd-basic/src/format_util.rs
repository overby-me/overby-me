//! `src/basic/format-util.c`

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
    pub struct FormatBytesFlag: u32 {
        /// Base 1024 rather than 1000.
        const USE_IEC = 1 << 0;
        /// One digit after the point if it is not 0.
        const BELOW_POINT = 1 << 1;
        const ALWAYS_POINT = 1 << 2;
        /// A `B` after values without another suffix.
        const TRAILING_B = 1 << 3;
    }
}

/// `None` for `u64::MAX`, which stands for no value.
pub fn format_bytes_full(t: u64, flag: FormatBytesFlag) -> Option<String> {
    if t == u64::MAX {
        return None;
    }
    let base: u64 = if flag.contains(FormatBytesFlag::USE_IEC) {
        1024
    } else {
        1000
    };
    let Some((exponent, suffix)) = (1u32..=6)
        .rev()
        .zip(["E", "P", "T", "G", "M", "K"])
        .find(|(e, _)| t >= base.pow(*e))
    else {
        return Some(format!(
            "{t}{}",
            if flag.contains(FormatBytesFlag::TRAILING_B) {
                "B"
            } else {
                ""
            }
        ));
    };
    let factor = base.pow(exponent);
    // In two steps, as the product would not fit for large values.
    let tenth = if exponent > 1 {
        t / base.pow(exponent - 1) * 10 / base % 10
    } else {
        t * 10 / factor % 10
    };
    let with_point = flag.contains(FormatBytesFlag::ALWAYS_POINT)
        || (flag.contains(FormatBytesFlag::BELOW_POINT) && tenth > 0);
    Some(if with_point {
        format!("{}.{tenth}{suffix}", t / factor)
    } else {
        format!("{}{suffix}", t / factor)
    })
}

/// `FORMAT_BYTES()`, e.g. `1.5G`. `u64::MAX` gives an empty string.
pub fn format_bytes(t: u64) -> String {
    let flag =
        FormatBytesFlag::USE_IEC | FormatBytesFlag::BELOW_POINT | FormatBytesFlag::TRAILING_B;
    format_bytes_full(t, flag).unwrap_or_default()
}

#[cfg(test)]
#[path = "tests/format_util.rs"]
mod tests;
