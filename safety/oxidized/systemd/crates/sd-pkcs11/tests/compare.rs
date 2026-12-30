//! Compares this crate with libp11-kit, `$P11KIT_LIBRARY`, on URIs, configurations and tokens, see docs/TESTING.md.
//! `$N` says how many random cases there are, `$SEED` which ones.

#[path = "compare/library.rs"]
mod library;
#[path = "compare/random.rs"]
mod random;

#[cfg(test)]
#[path = "compare/configuration.rs"]
mod configuration;
#[cfg(test)]
#[path = "compare/tokens.rs"]
mod tokens;
#[cfg(test)]
#[path = "compare/uris.rs"]
mod uris;
