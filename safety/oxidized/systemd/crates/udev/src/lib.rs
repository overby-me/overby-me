//! `src/udev`: what udevd and udevadm share. Modules and functions carry their upstream names.

#[macro_use(println)]
extern crate sd_basic;

pub mod blkid_util;
pub mod factory_reset;
pub mod link_config;
pub mod udev_builtin;
pub mod udev_builtin_blkid;
pub mod udev_builtin_btrfs;
pub mod udev_builtin_dissect_image;
pub mod udev_builtin_factory_reset;
pub mod udev_builtin_hwdb;
pub mod udev_builtin_input_id;
pub mod udev_builtin_keyboard;
pub mod udev_builtin_kmod;
pub mod udev_builtin_net_driver;
pub mod udev_builtin_net_id;
pub mod udev_builtin_net_setup_link;
pub mod udev_builtin_path_id;
pub mod udev_builtin_tpm2_id;
pub mod udev_builtin_uaccess;
pub mod udev_builtin_usb_id;
pub mod udev_config;
pub mod udev_def;
pub mod udev_dump;
pub mod udev_error;
pub mod udev_event;
pub mod udev_format;
pub mod udev_manager;
pub mod udev_node;
pub mod udev_rules;
pub mod udev_spawn;
mod udev_trace;
pub mod udev_varlink;
pub mod udev_watch;
pub mod udev_worker;
pub mod udevd;

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;
