//! The BPF programs of the manager: device policy, firewall, accounting and
//! the restrictions of file systems, interfaces and sockets.

use std::os::fd::OwnedFd;

use sd_basic::string_table;

string_table! {
    /// RestrictFileSystemAccess=
    pub enum RestrictFileSystemAccess {
        No = "no",
        Exec = "exec",
    }
}

/// What applies to the whole system and not a unit.
pub struct BpfState {
    /// Maps cgroup IDs to the file systems they may use.
    pub restrict_fs_map_fd: Option<OwnedFd>,
    pub restrict_fs_link_fd: Option<OwnedFd>,

    pub restrict_filesystem_access: RestrictFileSystemAccess,
    /// Links that keep the programs attached, by name.
    pub restrict_fsaccess_link_fds: Vec<(String, OwnedFd)>,
    pub restrict_fsaccess_bss_map_fd: Option<OwnedFd>,
    pub restrict_fsaccess_ptrace_filter: bool,
    pub restrict_fsaccess_foreign_bss: bool,
}

impl Default for BpfState {
    fn default() -> Self {
        Self {
            restrict_fs_map_fd: None,
            restrict_fs_link_fd: None,
            restrict_filesystem_access: RestrictFileSystemAccess::No,
            restrict_fsaccess_link_fds: Vec::new(),
            restrict_fsaccess_bss_map_fd: None,
            restrict_fsaccess_ptrace_filter: false,
            restrict_fsaccess_foreign_bss: false,
        }
    }
}

/// The links of RestrictFileSystemAccess= in the serialization.
pub const RESTRICT_FSACCESS_LINK_NAMES: [&str; 9] = [
    "restrict-fsaccess-bdev-setintegrity-link",
    "restrict-fsaccess-bdev-free-link",
    "restrict-fsaccess-bprm-check-link",
    "restrict-fsaccess-mmap-file-link",
    "restrict-fsaccess-file-mprotect-link",
    "restrict-fsaccess-ptrace-guard-link",
    "restrict-fsaccess-bpf-map-guard-link",
    "restrict-fsaccess-bpf-prog-guard-link",
    "restrict-fsaccess-bpf-guard-link",
];

pub use crate::bpf_restrict_fs::bpf_restrict_fs_setup;
pub use crate::bpf_restrict_fsaccess::{
    bpf_restrict_fsaccess_serialize, bpf_restrict_fsaccess_setup,
};
