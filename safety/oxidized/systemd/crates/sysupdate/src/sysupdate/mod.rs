//! `src/sysupdate/sysupdate.c`: systemd-sysupdate, split up by what it is about.

mod cmdline;
mod components;
mod context;
mod features;
mod show;
mod targets;
mod update;
mod update_sets;
mod varlink;

pub use cmdline::run;
pub use context::Context;
