//! The service manager, upstream's `src/core`.
//!
//! One module per C file, with the same function names. All state is in
//! [`manager::Manager`]; units and jobs are referred to by index. There is a
//! single thread and a single event loop: a function that starts something
//! returns right away, and hears of the outcome through an event.

#[macro_use(print)]
extern crate sd_basic;

#[macro_use]
pub mod log_unit;

pub mod apparmor_setup;
pub mod arena;
pub mod audit_fd;
pub mod automount;
pub mod bpf;
pub mod bpf_asm;
pub mod bpf_bind_iface;
pub mod bpf_devices;
pub mod bpf_firewall;
pub mod bpf_foreign;
pub mod bpf_link;
pub mod bpf_program;
pub mod bpf_restrict_fs;
pub mod bpf_restrict_fsaccess;
pub mod bpf_restrict_ifaces;
pub mod bpf_socket_bind;
#[cfg(test)]
mod bpf_test_util;
pub mod bpf_util;
pub mod bus_event;
pub mod bus_polkit;
pub mod cgroup;
pub mod clock_warp;
pub mod crash_handler;
pub mod dbus;
pub mod dbus_automount;
pub mod dbus_cgroup;
pub mod dbus_device;
pub mod dbus_execute;
pub mod dbus_job;
pub mod dbus_kill;
pub mod dbus_manager;
pub mod dbus_mount;
pub mod dbus_path;
pub mod dbus_scope;
pub mod dbus_service;
pub mod dbus_slice;
pub mod dbus_socket;
pub mod dbus_swap;
pub mod dbus_target;
pub mod dbus_timer;
pub mod dbus_unit;
pub mod dbus_util;
pub mod device;
pub mod dynamic_user;
pub mod efi_random;
pub mod emergency_action;
pub mod exec_credential;
pub mod execute;
pub mod execute_serialize;
pub mod generator_setup;
pub mod ima_setup;
pub mod import_creds;
pub mod ipe_setup;
pub mod job;
pub mod kill;
pub mod kmod_setup;
pub mod load_dropin;
#[expect(
    clippy::self_named_module_files,
    reason = "load_fragment.rs stays next to the other files that are named after one of C"
)]
pub mod load_fragment;
pub mod luo;
#[expect(
    clippy::self_named_module_files,
    reason = "manager.rs stays next to the other files that are named after one of C"
)]
pub mod manager;
pub mod manager_dump;
pub mod manager_serialize;
pub mod mount;
pub mod mount_monitor;
pub mod namespace;
pub mod path;
pub mod queue;
pub mod scope;
pub mod selinux_access;
pub mod selinux_setup;
#[expect(
    clippy::self_named_module_files,
    reason = "service.rs stays next to the other files that are named after one of C"
)]
pub mod service;
pub mod show_status;
pub mod slice;
pub mod smack_setup;
pub mod socket;
pub mod swap;
pub mod taint;
pub mod target;
pub mod timer;
pub mod transaction;
#[expect(
    clippy::self_named_module_files,
    reason = "unit.rs stays next to the other files that are named after one of C"
)]
pub mod unit;
pub mod unit_dependency_atom;
pub mod unit_printf;
pub mod unit_serialize;
pub mod varlink;
pub mod varlink_automount;
pub mod varlink_cgroup;
pub mod varlink_common;
pub mod varlink_dynamic_user;
pub mod varlink_event;
pub mod varlink_execute;
pub mod varlink_job;
pub mod varlink_kill;
pub mod varlink_manager;
pub mod varlink_metrics;
pub mod varlink_mount;
pub mod varlink_path;
pub mod varlink_scope;
pub mod varlink_service;
pub mod varlink_socket;
pub mod varlink_swap;
pub mod varlink_timer;
#[expect(
    clippy::self_named_module_files,
    reason = "varlink_unit.rs stays next to the other files that are named after one of C"
)]
pub mod varlink_unit;

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;
