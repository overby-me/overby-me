//! `src/basic/build.c`: what `--version` prints.

use crate::ansi_color::{ansi_highlight, ansi_normal, colors_enabled};

pub const PROJECT_VERSION: u32 = 262;
pub const PROJECT_VERSION_FULL: &str = "262.2";

pub use sd_basic::build::SYSTEMD_FEATURES;

fn systemd_features_with_color() -> String {
    let word = |w: &str| match w.as_bytes()[0] {
        b'+' => format!("\x1B[0;1;32m+\x1B[0;32m{}\x1B[0m", &w[1..]),
        b'-' => format!("\x1B[0;1;31m-\x1B[0;31m{}\x1B[0m", &w[1..]),
        _ => w.to_string(),
    };
    SYSTEMD_FEATURES
        .split(' ')
        .map(word)
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn version() {
    let features = if colors_enabled() {
        systemd_features_with_color()
    } else {
        SYSTEMD_FEATURES.to_string()
    };
    println!(
        "{}systemd {PROJECT_VERSION}{} ({PROJECT_VERSION_FULL})\n{features}",
        ansi_highlight(),
        ansi_normal()
    );
}

/// Used by udev, where dracut relies on a single integer.
pub fn version_only() {
    println!("{PROJECT_VERSION}");
}
