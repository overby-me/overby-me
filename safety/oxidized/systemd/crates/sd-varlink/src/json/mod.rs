//! What of `sd-json` is about taking objects apart, on top of [`sd_basic::json`].

mod dispatch;
#[cfg(test)]
mod tests;

pub use dispatch::*;
pub use sd_basic::json::*;
