//! `src/sysupdate`: what systemd-sysupdate, systemd-sysupdated and updatectl are made of.

#[macro_use(eprint, eprintln, println)]
extern crate sd_basic;

pub mod sysupdate;
mod sysupdate_cache;
mod sysupdate_cleanup;
mod sysupdate_config;
mod sysupdate_feature;
mod sysupdate_instance;
mod sysupdate_partition;
mod sysupdate_pattern;
mod sysupdate_resource;
mod sysupdate_target;
mod sysupdate_transfer;
mod sysupdate_update_set;
mod sysupdate_update_set_flags;
mod sysupdate_util;
pub mod sysupdated;
pub mod updatectl;
