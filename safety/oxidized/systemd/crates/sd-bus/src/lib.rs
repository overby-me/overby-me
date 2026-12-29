//! The D-Bus client and server library, a port of upstream's `src/libsystemd/sd-bus`.
//!
//! One module per C file. A `Bus` is a connection, `process()` returns the messages that come in.
//! Those that are calls go to an `ObjectServer`, replies carry the cookie `send_with_reply()`
//! returned. Nothing is called back, and nothing blocks but what is documented to.

pub mod bus_container;
pub mod bus_control;
mod bus_convenience;
pub mod bus_creds;
pub mod bus_dump;
pub mod bus_dump_json;
pub mod bus_internal;
pub mod bus_introspect;
pub mod bus_match;
pub mod bus_message;
pub mod bus_message_util;
pub mod bus_objects;
pub mod bus_polkit;
pub mod bus_protocol;
pub mod bus_signature;
mod bus_socket;
pub mod bus_track;
pub mod bus_type;
pub mod bus_util;
pub mod codec;
pub mod error;
pub mod names;
mod sd_bus;
mod sys;

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;

pub use bus_control::{
    SD_BUS_NAME_ALLOW_REPLACEMENT, SD_BUS_NAME_QUEUE, SD_BUS_NAME_REPLACE_EXISTING,
};
pub use bus_convenience::struct_contents;
pub use bus_creds::Creds;
pub use bus_dump::DumpFlags;
pub use bus_match::{MatchKey, MatchRule, MatchScope};
pub use bus_message::{Basic, Message, MessageType};
pub use bus_objects::{ObjectContext, ObjectServer, Slot, Vtable, VtableEntry};
pub use bus_track::Track;
pub use codec::{
    BorrowedPairs, Decode, DecodeArgs, DictEntry, Encode, EncodeArgs, ObjectPath, Signature,
    UnixFd, Value, Variant,
};
pub use error::{BusResult, Error};
pub use sd_basic::id128::Id128;
pub use sd_basic::runtime_scope::RuntimeScope;
pub use sd_bus::{
    BUS_DEFAULT_TIMEOUT, Bus, BusState, DEFAULT_SYSTEM_BUS_ADDRESS, PeerCreds, Processed, WeakBus,
    address_machine, address_system_remote, machine_spec_is_current_identity,
};
pub use sys::{fork_for_child, reset_signals, run_in_child};
