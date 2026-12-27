//! `src/test/test-bpf-token.c`: whether the BPF file system that PrivateBPF= mounts lets its owner
//! have a token.

sd_basic::link_shared_library!();

use std::fs::File;
use std::os::fd::AsFd;
use std::process::ExitCode;

use sd_basic::errno::errno_of;
use sd_basic::log::log_setup;
use sd_basic::{Result, log_error_errno, log_info};
use systemd_core::bpf_util::bpf_token_create;

fn run() -> Result {
    let bpffs = File::open("/sys/fs/bpf")
        .map_err(|e| log_error_errno!(errno_of(&e), "Failed to open '/sys/fs/bpf'"))?;
    bpf_token_create(bpffs.as_fd())
        .map_err(|e| log_error_errno!(e, "Failed to create bpf token"))?;
    log_info!("Successfully created token fd.");
    Ok(())
}

fn main() -> ExitCode {
    log_setup();
    run().map_or(ExitCode::FAILURE, |()| ExitCode::SUCCESS)
}
