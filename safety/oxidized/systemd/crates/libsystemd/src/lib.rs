//! libsystemd.so.0: the C interface of upstream's `src/systemd/*.h`, for programs that were compiled against upstream's headers.
//!
//! One module stands for one header. What a function does is in the library crates. Here is what only C has: pointers that may be NULL,
//! memory that the caller frees with `free()`, and the checks of `assert_return()`, in upstream's order.
//!
//! `libsystemd.sym` is upstream's, and `tools/check-symbols.nu` compares it with what the library exports.

#![allow(non_camel_case_types, reason = "the names are those of the C headers")]
#![allow(
    clippy::missing_safety_doc,
    reason = "the contract of each function is its manual page"
)]
#![allow(
    clippy::missing_panics_doc,
    reason = "as in C, only a program that uses freed objects sees a failed assertion"
)]
#![allow(
    clippy::multiple_unsafe_ops_per_block,
    reason = "whatever a function does with its arguments is allowed by the same promise of its caller"
)]

mod ffi;
mod origin_id;
pub mod sd_bus;
pub mod sd_daemon;
pub mod sd_device;
pub mod sd_event;
pub mod sd_hwdb;
pub mod sd_id128;
pub mod sd_journal;
pub mod sd_json;
pub mod sd_login;
pub mod sd_path;
pub mod sd_varlink;
pub mod sd_varlink_idl;
