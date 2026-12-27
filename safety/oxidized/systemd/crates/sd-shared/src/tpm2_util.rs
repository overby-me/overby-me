//! The part of `src/shared/tpm2-util.c` that prints whether there is a TPM.

use sd_basic::ansi_color::{ansi_green, ansi_normal, ansi_red, ansi_yellow};
use sd_basic::tpm2_util::{Tpm2Support, tpm2_support};

fn print_field(prefix: &str, name: &str, supported: bool) {
    let (color, sign) = if supported {
        (ansi_green(), '+')
    } else {
        (ansi_red(), '-')
    };
    println!("{prefix}{color}{sign}{name}{}", ansi_normal());
}

/// For the verb `has-tpm2`. Returns the bits of what is missing, as an exit status.
pub fn verb_has_tpm2_generic(quiet: bool) -> i32 {
    let s = tpm2_support();
    if !quiet {
        let (color, answer) = if s == Tpm2Support::FULL {
            (ansi_green(), "yes")
        } else if s.is_empty() {
            (ansi_red(), "no")
        } else {
            (ansi_yellow(), "partial")
        };
        println!("{color}{answer}{}", ansi_normal());
        for (prefix, name, flag) in [
            ("", "firmware", Tpm2Support::FIRMWARE),
            ("", "driver", Tpm2Support::DRIVER),
            ("", "system", Tpm2Support::SYSTEM),
            ("", "subsystem", Tpm2Support::SUBSYSTEM),
            ("", "libraries", Tpm2Support::LIBRARIES),
            ("  ", "libtss2-esys.so.0", Tpm2Support::LIBTSS2_ESYS),
            ("  ", "libtss2-rc.so.0", Tpm2Support::LIBTSS2_RC),
            ("  ", "libtss2-mu.so.0", Tpm2Support::LIBTSS2_MU),
        ] {
            print_field(prefix, name, s.contains(flag));
        }
    }
    (!s & Tpm2Support::API).bits() as i32
}
