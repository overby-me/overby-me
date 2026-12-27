//! What the daemons have in common besides the libraries: connections to the bus and Varlink servers in the event loop,
//! polkit, and what upstream keeps in `src/shared` for services.
//!
//! The state of a daemon contains a [`Daemon`], and all handlers get that state. Handlers that want a method of the
//! latter reach it by [`Application::daemon`].

#[macro_use(print)]
extern crate sd_basic;

pub mod bus_event;
pub mod bus_log_control_api;
pub mod bus_object;
pub mod bus_polkit;
pub mod bus_track;
pub mod daemon;
pub mod event_source;
pub mod sd_resolve;
pub mod service_util;
pub mod varlink_event;
pub mod worker;

pub use bus_event::{BusEventState, BusMatchHandler, BusReplyHandler, BusSlot, HasBus};
pub use bus_track::BusTrack;
pub use daemon::{Application, Daemon};
pub use sd_basic::{Errno, Result};
pub use varlink_event::{AttachedClient, AttachedServer, LinkState, VarlinkLink, VarlinkServer};
