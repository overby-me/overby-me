//! libsystemd-shared-262.so: the library crates once for all programs, instead of a copy in each of them. Rust's standard library is
//! in there as well.
//!
//! This is as private as upstream's: its symbols carry a hash of the compiler and the sources, so it only works for the programs that
//! were built together with it. Hence the version in its name, see `build.rs`.
//!
//! A program takes part with `sd_basic::link_shared_library!()` and a dependency on this crate, both of which `tools/link-shared.nu`
//! adds, and is linked like that by `tools/build-shared.nu`. Whatever else cargo builds has its own copy: tests, and the modules and
//! plugins that are loaded into programs of others.

#[cfg(systemd_shared)]
pub use {
    libsystemd_network, sd_archive, sd_basic, sd_blkid, sd_boot_shared, sd_bpf, sd_bus,
    sd_bus_shared, sd_compress, sd_crypt_hash, sd_cryptsetup, sd_daemon_shared, sd_device,
    sd_dissect, sd_dns, sd_driver, sd_elf, sd_event, sd_fdisk, sd_home_shared, sd_hwdb, sd_idn,
    sd_journal, sd_machine_shared, sd_net_shared, sd_netlink, sd_pkcs11, sd_pwquality, sd_shared,
    sd_tpm2, sd_userdb, sd_varlink, sd_xkb,
};

#[cfg(systemd_shared)]
const _: () = assert!(
    sd_basic::build::PROJECT_VERSION == 262,
    "the version in build.rs is another one"
);
