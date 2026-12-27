//! The interfaces of systemd's services, one module per `varlink-*.c` file upstream.
//!
//! They were made with `examples/idl-from-c.rs` and are maintained by hand between systemd
//! versions. `tests/interfaces.rs` compares them with upstream's. The same symbol names as in C,
//! in Rust's spelling: `vl_type_JobType` is `TYPE_JOB_TYPE`, and so on.

use crate::idl::*;

macro_rules! man {
    ($page:literal) => {
        concat!(
            "https://www.freedesktop.org/software/systemd/man/262/",
            $page
        )
    };
}

/// Upstream lost the slashes in some of the links, and so what clients see has none either.
macro_rules! man_without_slashes {
    ($page:literal) => {
        concat!("https://www.freedesktop.org/software/systemd/man262", $page)
    };
}

pub mod varlink_idl_common;
pub mod varlink_io_systemd;
pub mod varlink_io_systemd_ask_password;
pub mod varlink_io_systemd_boot_control;
pub mod varlink_io_systemd_credentials;
pub mod varlink_io_systemd_crypt_enroll;
pub mod varlink_io_systemd_factory_reset;
pub mod varlink_io_systemd_hostname;
pub mod varlink_io_systemd_import;
pub mod varlink_io_systemd_instance_metadata;
pub mod varlink_io_systemd_job;
pub mod varlink_io_systemd_journal;
pub mod varlink_io_systemd_journal_access;
pub mod varlink_io_systemd_login;
pub mod varlink_io_systemd_machine;
pub mod varlink_io_systemd_machine_image;
pub mod varlink_io_systemd_machine_instance;
pub mod varlink_io_systemd_managed_oom;
pub mod varlink_io_systemd_manager;
pub mod varlink_io_systemd_metrics;
pub mod varlink_io_systemd_mount_file_system;
pub mod varlink_io_systemd_mute_console;
pub mod varlink_io_systemd_namespace_resource;
pub mod varlink_io_systemd_network;
pub mod varlink_io_systemd_network_link;
pub mod varlink_io_systemd_oom;
pub mod varlink_io_systemd_oom_prekill;
pub mod varlink_io_systemd_pcr_extend;
pub mod varlink_io_systemd_pcr_lock;
pub mod varlink_io_systemd_repart;
pub mod varlink_io_systemd_report;
pub mod varlink_io_systemd_report_signer;
pub mod varlink_io_systemd_report_uploader;
pub mod varlink_io_systemd_resolve;
pub mod varlink_io_systemd_resolve_hook;
pub mod varlink_io_systemd_resolve_monitor;
pub mod varlink_io_systemd_service;
pub mod varlink_io_systemd_shutdown;
pub mod varlink_io_systemd_storage_provider;
pub mod varlink_io_systemd_sys_install;
pub mod varlink_io_systemd_sys_update;
pub mod varlink_io_systemd_sys_update_notify;
pub mod varlink_io_systemd_sysext;
pub mod varlink_io_systemd_udev;
pub mod varlink_io_systemd_unit;
pub mod varlink_io_systemd_user_database;
pub mod varlink_io_systemd_virtual_machine_instance;
pub mod varlink_org_varlink_service;

/// `VARLINK_DEFINE_POLKIT_INPUT`, for methods that take polkit's flag for interactive
/// authentication.
pub const POLKIT_INPUT_COMMENT: Field = comment(
    "Controls whether interactive authentication (via polkit) shall be allowed. If unspecified defaults to false.",
);
pub const POLKIT_INPUT: Field = input("allowInteractiveAuthentication", BOOL, NULLABLE);

/// Every interface there is.
pub static ALL: &[&Interface] = &[
    &varlink_io_systemd::VL_INTERFACE_IO_SYSTEMD,
    &varlink_org_varlink_service::VL_INTERFACE_ORG_VARLINK_SERVICE,
    &varlink_io_systemd_ask_password::VL_INTERFACE_IO_SYSTEMD_ASK_PASSWORD,
    &varlink_io_systemd_boot_control::VL_INTERFACE_IO_SYSTEMD_BOOT_CONTROL,
    &varlink_io_systemd_credentials::VL_INTERFACE_IO_SYSTEMD_CREDENTIALS,
    &varlink_io_systemd_crypt_enroll::VL_INTERFACE_IO_SYSTEMD_CRYPT_ENROLL,
    &varlink_io_systemd_factory_reset::VL_INTERFACE_IO_SYSTEMD_FACTORY_RESET,
    &varlink_io_systemd_hostname::VL_INTERFACE_IO_SYSTEMD_HOSTNAME,
    &varlink_io_systemd_import::VL_INTERFACE_IO_SYSTEMD_IMPORT,
    &varlink_io_systemd_instance_metadata::VL_INTERFACE_IO_SYSTEMD_INSTANCE_METADATA,
    &varlink_io_systemd_job::VL_INTERFACE_IO_SYSTEMD_JOB,
    &varlink_io_systemd_journal::VL_INTERFACE_IO_SYSTEMD_JOURNAL,
    &varlink_io_systemd_journal_access::VL_INTERFACE_IO_SYSTEMD_JOURNAL_ACCESS,
    &varlink_io_systemd_login::VL_INTERFACE_IO_SYSTEMD_LOGIN,
    &varlink_io_systemd_machine::VL_INTERFACE_IO_SYSTEMD_MACHINE,
    &varlink_io_systemd_machine_image::VL_INTERFACE_IO_SYSTEMD_MACHINE_IMAGE,
    &varlink_io_systemd_machine_instance::VL_INTERFACE_IO_SYSTEMD_MACHINE_INSTANCE,
    &varlink_io_systemd_managed_oom::VL_INTERFACE_IO_SYSTEMD_MANAGED_OOM,
    &varlink_io_systemd_manager::VL_INTERFACE_IO_SYSTEMD_MANAGER,
    &varlink_io_systemd_metrics::VL_INTERFACE_IO_SYSTEMD_METRICS,
    &varlink_io_systemd_mount_file_system::VL_INTERFACE_IO_SYSTEMD_MOUNT_FILE_SYSTEM,
    &varlink_io_systemd_mute_console::VL_INTERFACE_IO_SYSTEMD_MUTE_CONSOLE,
    &varlink_io_systemd_namespace_resource::VL_INTERFACE_IO_SYSTEMD_NAMESPACE_RESOURCE,
    &varlink_io_systemd_network_link::VL_INTERFACE_IO_SYSTEMD_NETWORK_LINK,
    &varlink_io_systemd_network::VL_INTERFACE_IO_SYSTEMD_NETWORK,
    &varlink_io_systemd_pcr_extend::VL_INTERFACE_IO_SYSTEMD_PCR_EXTEND,
    &varlink_io_systemd_pcr_lock::VL_INTERFACE_IO_SYSTEMD_PCR_LOCK,
    &varlink_io_systemd_repart::VL_INTERFACE_IO_SYSTEMD_REPART,
    &varlink_io_systemd_report_signer::VL_INTERFACE_IO_SYSTEMD_REPORT_SIGNER,
    &varlink_io_systemd_report_uploader::VL_INTERFACE_IO_SYSTEMD_REPORT_UPLOADER,
    &varlink_io_systemd_report::VL_INTERFACE_IO_SYSTEMD_REPORT,
    &varlink_io_systemd_resolve_hook::VL_INTERFACE_IO_SYSTEMD_RESOLVE_HOOK,
    &varlink_io_systemd_resolve_monitor::VL_INTERFACE_IO_SYSTEMD_RESOLVE_MONITOR,
    &varlink_io_systemd_resolve::VL_INTERFACE_IO_SYSTEMD_RESOLVE,
    &varlink_io_systemd_shutdown::VL_INTERFACE_IO_SYSTEMD_SHUTDOWN,
    &varlink_io_systemd_storage_provider::VL_INTERFACE_IO_SYSTEMD_STORAGE_PROVIDER,
    &varlink_io_systemd_sys_install::VL_INTERFACE_IO_SYSTEMD_SYS_INSTALL,
    &varlink_io_systemd_sys_update_notify::VL_INTERFACE_IO_SYSTEMD_SYS_UPDATE_NOTIFY,
    &varlink_io_systemd_sys_update::VL_INTERFACE_IO_SYSTEMD_SYS_UPDATE,
    &varlink_io_systemd_udev::VL_INTERFACE_IO_SYSTEMD_UDEV,
    &varlink_io_systemd_unit::VL_INTERFACE_IO_SYSTEMD_UNIT,
    &varlink_io_systemd_user_database::VL_INTERFACE_IO_SYSTEMD_USER_DATABASE,
    &varlink_io_systemd_virtual_machine_instance::VL_INTERFACE_IO_SYSTEMD_VIRTUAL_MACHINE_INSTANCE,
    &varlink_io_systemd_oom_prekill::VL_INTERFACE_IO_SYSTEMD_OOM_PREKILL,
    &varlink_io_systemd_oom::VL_INTERFACE_IO_SYSTEMD_OOM,
    &varlink_io_systemd_service::VL_INTERFACE_IO_SYSTEMD_SERVICE,
    &varlink_io_systemd_sysext::VL_INTERFACE_IO_SYSTEMD_SYSEXT,
];
