//! `sd-bus.h`, `sd-bus-vtable.h` and `sd-bus-protocol.h`: upstream's `src/libsystemd/sd-bus`, function by function, with raw pointers.
//!
//! The crate `sd-bus` has another object model: no slots, no references that callbacks may drop. A callback of a C program may unref,
//! close or process the bus and free the object it is called for, so no Rust reference to such an object lives across a call here,
//! and each object belongs to whoever counts its references, as in C.
//!
//! What all functions rely on: pointers are NULL or point to a live object of the type, strings end with a NUL byte, `ret` pointers
//! are valid for writes, and one thread at a time uses a bus and everything that belongs to it. `assert_return!` checks what C checks.

#![allow(
    unsafe_op_in_unsafe_fn,
    clippy::missing_const_for_thread_local,
    reason = "nearly every operation here is one on a raw pointer, and all of them rely on the same promises, see above"
)]
#![allow(
    clippy::too_many_arguments,
    reason = "the prototypes are those of sd-bus.h"
)]

mod address;
mod bus;
mod control;
mod convenience;
mod creds;
mod dump;
mod dump_json;
mod error;
mod event;
mod internal;
mod introspect;
mod matches;
mod message;
mod objects;
mod open;
mod process;
mod signature;
mod slot;
mod socket;
mod track;
mod types;
mod util;

pub use bus::*;
pub use control::*;
pub use convenience::*;
pub use creds::*;
pub use dump::*;
pub use dump_json::*;
pub use error::*;
pub use event::*;
pub use internal::*;
pub use message::*;
pub use objects::*;
pub use open::*;
pub use process::*;
pub use slot::*;
pub use track::*;
pub use types::*;

#[cfg(test)]
#[path = "../tests/fuzz.rs"]
mod fuzz_tests;

#[cfg(test)]
#[path = "../tests/bus_cleanup.rs"]
mod cleanup_tests;
