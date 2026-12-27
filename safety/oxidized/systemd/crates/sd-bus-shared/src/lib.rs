//! What upstream's `src/shared` has for clients of the bus, above all of the service manager.
//! Modules and functions carry their upstream names.
//!
//! There are no callbacks as in sd-bus. Whoever waits for something runs `Bus::process()` and hands
//! each message on, see `bus_wait_for_jobs()`.

// The log macros are called for their effect, and evaluate to the error they were given.
#![allow(clippy::manual_inspect)]

#[macro_use(print, println)]
extern crate sd_basic;

pub mod bus_event;
pub mod bus_locator;
pub mod bus_map_properties;
pub mod bus_message_util;
pub mod bus_print_properties;
pub mod bus_unit_procs;
pub mod bus_unit_util;
pub mod bus_util;
pub mod bus_wait_for_jobs;
pub mod bus_wait_for_units;
pub mod cgroup_show;
pub mod parse_argument;
pub mod verb_log_control;

pub use sd_basic::{Errno, Result};
