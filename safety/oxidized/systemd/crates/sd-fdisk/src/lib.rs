//! Reads, changes and writes GUID partition tables (GPT).
//!
//! This is what systemd uses of libfdisk, translated from util-linux 2.42.4 (LGPL-2.1-or-later): `gpt.c`, and of `context.c`,
//! `alignment.c`, `partition.c`, `table.c` and `utils.c` what belongs to it. For the same steps the same bytes end up on the disk,
//! in both headers, both arrays and the protective MBR. Not here are questions to a user, scripts, wiping, messages, and the tables of
//! DOS, BSD, SGI and Sun: that there is one of them is noticed, but it can only be replaced.
//!
//! Sizes and positions are in sectors of the device. What is on the disk is from people whom nobody trusts, so whatever does not fit is
//! an error, and nothing is written then.

mod alignment;
mod context;
mod gpt;
mod names;
mod partition;

pub use context::FdiskContext;
pub use names::fdisk_partname;
pub use partition::FdiskPartition;

#[cfg(test)]
#[path = "tests/fuzz.rs"]
mod fuzz_tests;
