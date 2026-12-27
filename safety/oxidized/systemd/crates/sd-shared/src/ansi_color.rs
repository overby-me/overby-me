//! sd-basic's `ansi-color`, and the sequences that only tables, links and help
//! texts need.

pub use sd_basic::ansi_color::*;

pub const ANSI_OSC: &str = "\x1B]";
pub const ANSI_ST: &str = "\x1B\\";

pub fn ansi_add_underline_grey() -> &'static str {
    if underline_enabled() {
        "\x1B[4m\x1B[58:5:245m"
    } else {
        ""
    }
}

pub fn ansi_add_italics() -> &'static str {
    if underline_enabled() { "\x1B[3m" } else { "" }
}

pub fn ansi_grey_underline() -> &'static str {
    match get_color_mode() {
        _ if !underline_enabled() => ansi_grey(),
        ColorMode::C16 => "\x1B[0;4;90m",
        ColorMode::C256 => "\x1B[0;4;90m\x1B[0;4;38:5:245m",
        _ => "\x1B[0;4;38:5:245m",
    }
}
