//! What libp11-kit does for the programs of systemd: it finds the modules for security tokens that are configured, loads and starts them, and
//! reads and writes the URIs that name a token or an object on one (RFC 7512). A translation of p11-kit 0.26.5 under its BSD license, which is in
//! `LICENSE`.
//!
//! - [`Uri`]: `uri.c`, `url.c`.
//! - [`Modules`]: `modules.c`, `conf.c`, `lexer.c`: which modules there are, in the order of their priority.
//! - [`Module`] and [`Session`]: the functions of a module that systemd calls. What a module returns is checked here, so nobody else has to call
//!   one or to doubt what it says.
//! - Modules with `remote:` run in another process, and are called through its protocol: `rpc-client.c`, `rpc-message.c`, `rpc-transport.c`. So are
//!   all others in systemd-driver-host if `$SYSTEMD_OPTION_DRIVERS` is `process`.
//! - [`serve()`]: the other end of that protocol, `rpc-server.c`.
//!
//! The modules are libraries in C by the makers of the tokens. They stay outside, see docs/ARCHITECTURE.md.
//!
//! Not there: the proxy module, the trust module, functions of PKCS#11 that systemd does not call, `log-calls`, and several users of the modules in
//! one process at the same time.

pub mod capi;
mod config;
mod error;
mod library;
mod message;
mod module;
mod modules;
mod remote;
mod serve;
mod uri;

pub use capi::*;
pub use config::Directories;
pub use error::Error;
pub use library::Library;
#[doc(hidden)]
pub use module::Calls;
pub use module::{FindError, Mechanism, Module, Session, Wanted};
pub use modules::Modules;
#[doc(hidden)]
pub use serve::answer;
pub use serve::serve;
pub use uri::{Attribute, For, Uri, UriError};

pub type Result<T = ()> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests;
