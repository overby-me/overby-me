//! What upstream keeps in `src/basic` and `src/fundamental`: the helpers every
//! component builds on. Modules and functions carry their upstream names.

#[macro_use]
pub mod stdio;

pub mod ansi_color;
pub mod errno;
#[macro_use]
pub mod string_table;
#[macro_use]
pub mod log;
pub mod sd_messages;
pub mod siphash24;
pub mod special;
pub mod time;
pub mod unit_def;

pub mod acl_util;
pub mod acpi_fpdt;
pub mod af_list;
pub mod apparmor_util;
pub mod architecture;
pub mod argv_util;
pub mod ask_password_agent;
pub mod ask_password_api;
pub mod async_util;
pub mod audit_util;
pub mod barrier;
pub mod base_filesystem;
pub mod battery_util;
pub mod binfmt_util;
pub mod bitmap;
pub mod blockdev_util;
pub mod boot_timestamps;
pub mod btrfs_util;
pub mod build;
pub mod build_path;
pub mod bus_label;
pub mod calendarspec;
pub mod capability_util;
pub mod capsule_util;
pub mod cgroup_show;
pub mod cgroup_util;
pub mod chase;
pub mod chattr_util;
pub mod chid;
pub mod chown_recursive;
pub mod clean_ipc;
pub mod clock_util;
pub mod color_util;
pub mod common_signal;
pub mod compare_operator;
pub mod condition;
pub mod conf_files;
pub mod conf_parser;
pub mod confidential_virt;
pub mod config;
pub mod constants;
pub mod copy;
pub mod coredump_util;
pub mod cpu_set_util;
pub mod creds_util;
pub mod cryptsetup_params;
pub mod daemon_util;
pub mod data_fd_util;
pub mod dev_setup;
pub mod device_nodes;
pub mod devnum_util;
pub mod dirent_util;
#[macro_use]
pub mod dlopen_note;
pub mod dlfcn_util;
pub mod dropin;
pub mod edid;
pub mod edit_util;
pub mod efi_api;
pub mod efi_loader;
pub mod efivars;
pub mod env_file;
pub mod env_util;
pub mod escape;
pub mod ether_addr_util;
pub mod exec_util;
pub mod exit_status;
pub mod extract_word;
pub mod fd_util;
pub mod fdset;
pub mod fileio;
pub mod filesystems;
pub mod firstboot_util;
pub mod fork_notify;
pub mod format_ifname;
pub mod format_util;
pub mod fs_util;
pub mod fstab_util;
pub mod glob_util;
pub mod glyph_util;
pub mod gpt;
pub mod hexdecoct;
pub mod hibernate_util;
pub mod hmac;
pub mod hostname_setup;
pub mod hostname_util;
pub mod id128;
pub mod id128_print;
pub mod ima_util;
pub mod image_policy;
pub mod in_addr_prefix_util;
pub mod in_addr_util;
pub mod initrd_cpio;
pub mod initrd_util;
pub mod inotify_util;
pub mod install;
pub mod install_printf;
pub mod io_util;
pub mod ioctl;
pub mod ioprio_util;
pub mod ip_protocol_list;
pub mod journal_util;
pub mod json;
pub mod kbd_util;
pub mod killall;
pub mod label_util;
pub mod libaudit_util;
pub mod libmount_util;
pub mod limits_util;
pub mod locale_setup;
pub mod locale_util;
pub mod lock_util;
pub mod login_util;
pub mod loopback_setup;
pub mod lsm_util;
pub mod luo_util;
pub mod machine_credential;
pub mod machine_id_setup;
pub mod memfd_util;
pub mod memory_util;
pub mod missing_syscall;
pub mod mkdir;
pub mod module_util;
pub mod mount_options;
pub mod mount_setup;
pub mod mount_util;
pub mod mountpoint_util;
pub mod namespace_util;
pub mod notify_recv;
pub mod nsflags;
pub mod nulstr_util;
pub mod numa_util;
pub mod open_file;
pub mod os_util;
pub mod osc_context;
pub mod pam_util;
pub mod parse_helpers;
pub mod parse_util;
pub mod path_lookup;
pub mod path_util;
pub mod pcre2_util;
pub mod percent_util;
pub mod pidfd_util;
pub mod pidref;
pub mod plymouth_util;
pub mod polkit_agent;
pub mod printk_util;
pub mod proc_cmdline;
pub mod process_util;
pub mod procfs_util;
pub mod prompt_util;
pub mod psi_util;
pub mod qrcode_util;
pub mod qrencode;
pub mod quota_util;
pub mod random_util;
pub mod reboot_util;
pub mod recovery_key;
pub mod recurse_dir;
pub mod rlimit_util;
pub mod rm_rf;
pub mod runtime_scope;
pub mod sd_daemon;
pub mod sd_login;
pub mod sd_path;
pub mod seccomp_bpf;
pub mod seccomp_util;
pub mod securebits_util;
pub mod selinux;
pub mod selinux_util;
pub mod serialize;
pub mod sha1;
pub mod sha256;
pub mod shift_uid;
pub mod signal_util;
pub mod sleep_config;
pub mod smack_util;
pub mod smbios11;
pub mod socket_address;
pub mod socket_label;
pub mod socket_netlink;
pub mod socket_util;
pub mod specifier;
pub mod stat_util;
pub mod string_util;
pub mod strv;
pub mod switch_root;
pub mod sync_util;
pub mod syscall_filter_sets;
pub mod syscall_list;
pub mod sysctl_util;
pub mod syslog_util;
pub mod table_lookup;
pub mod terminal_util;
pub mod tmpfile_util;
pub mod tomoyo_util;
pub mod tpm2_util;
pub mod uid_classification;
pub mod uid_range;
pub mod umask_util;
pub mod unit_file;
pub mod unit_name;
pub mod user_util;
pub mod utf8;
pub mod utmp_wtmp;
pub mod vconsole_util;
pub mod virt;
pub mod volatile_util;
pub mod vpick;
pub mod vsock_util;
pub mod wall;
pub mod watchdog;
pub mod web_util;
pub mod xattr_util;

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;

pub use errno::{Errno, Result};

/// In the root of every program: with `--cfg systemd_shared`, it takes the library crates from libsystemd-shared-262.so
/// instead of a copy of its own. rustc only looks at a crate that is mentioned.
#[cfg(systemd_shared)]
#[macro_export]
macro_rules! link_shared_library {
    () => {
        use ::systemd_shared as _;
    };
}

/// In the root of every program: with `--cfg systemd_multicall`, that of tools/build-static.nu, it is a function of a larger program.
#[cfg(systemd_multicall)]
#[macro_export]
macro_rules! link_shared_library {
    () => {
        #[allow(dead_code, reason = "PID 1 stays a program of its own")]
        #[doc(hidden)]
        pub fn __main() -> ::std::process::ExitCode {
            $crate::IntoExitCode::into_exit_code(crate::main())
        }
    };
}

/// What `main()` returns.
#[cfg(systemd_multicall)]
#[doc(hidden)]
pub trait IntoExitCode {
    fn into_exit_code(self) -> std::process::ExitCode;
}

#[cfg(systemd_multicall)]
impl IntoExitCode for std::process::ExitCode {
    fn into_exit_code(self) -> std::process::ExitCode {
        self
    }
}

#[cfg(systemd_multicall)]
impl IntoExitCode for i32 {
    fn into_exit_code(self) -> std::process::ExitCode {
        std::process::ExitCode::from(self as u8)
    }
}

/// In the root of every program, for builds with `--cfg systemd_shared` or `--cfg systemd_multicall`. This is neither.
#[cfg(not(any(systemd_shared, systemd_multicall)))]
#[macro_export]
macro_rules! link_shared_library {
    () => {};
}
