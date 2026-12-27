//! The verbs of `analyze-has-tpm2.c`, `analyze-nvpcrs.c`, `analyze-pcrs.c` and `analyze-srk.c`, which are in sd-tpm2.

use sd_basic::Result;
use sd_tpm2::analyze::{self, OutputOptions};

use crate::analyze::Args;

fn output_options(args: &Args) -> OutputOptions {
    OutputOptions {
        json_format_flags: args.json_format_flags,
        pager_flags: args.pager_flags,
    }
}

pub fn verb_has_tpm2(_argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    Ok(analyze::verb_has_tpm2(args.quiet))
}

pub fn verb_identify_tpm2(_argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    analyze::verb_identify_tpm2(output_options(args))
}

pub fn verb_pcrs(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    analyze::verb_pcrs(&argv[1..], output_options(args))
}

pub fn verb_nvpcrs(argv: &[String], _data: usize, args: &mut Args) -> Result<i32> {
    analyze::verb_nvpcrs(&argv[1..], output_options(args))
}

pub fn verb_srk(_argv: &[String], _data: usize, _args: &mut Args) -> Result<i32> {
    analyze::verb_srk()
}
