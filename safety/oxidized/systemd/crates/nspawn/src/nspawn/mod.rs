//! `src/nspawn/nspawn.c`

mod inner_child;
pub mod options;
mod outer_child;
mod run;
mod run_container;
mod settings_merge;
mod setup;

pub use run::run;
