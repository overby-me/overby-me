//! `src/repart/repart.c`, in parts. The methods of [`types::Context`] carry the names of the functions.

pub mod allocate;
pub mod apply;
pub mod blocks;
pub mod config;
pub mod disk;
pub mod dump;
pub mod encrypt;
pub mod fstab;
pub mod minimize;
pub mod mkfs;
pub mod populate;
pub mod sources;
pub mod table;
pub mod target;
pub mod types;
pub mod verity;
pub mod wipe;

#[cfg(test)]
mod tests;
