//! Upstream's ukify and ours, given the same to do: the same messages, status and files, down to the last byte.
//!
//! `UKIFY_REFERENCE="python3 PREFIX/bin/ukify" cargo test -p ukify --test compare -- --ignored --nocapture`, with pefile for Python. The plugin of
//! kernel-install is that in the same installation. Tools for signing
//! are used if they are in `$PATH`. `$N` is the number of cases in each group, and `$SEED` decides which ones.

#[path = "compare/cases.rs"]
mod cases;
#[path = "compare/harness.rs"]
mod harness;
#[path = "compare/inputs.rs"]
mod inputs;

use harness::compare;

#[test]
#[ignore = "needs $UKIFY_REFERENCE"]
fn build() {
    compare("build", cases::build);
}

#[test]
#[ignore = "needs $UKIFY_REFERENCE"]
fn sign() {
    compare("sign", cases::sign);
}

#[test]
#[ignore = "needs $UKIFY_REFERENCE"]
fn broken_images() {
    compare("broken images", cases::broken);
}

#[test]
#[ignore = "needs $UKIFY_REFERENCE"]
fn inspect() {
    compare("inspect", cases::inspect);
}

#[test]
#[ignore = "needs $UKIFY_REFERENCE"]
fn settings() {
    compare("settings", cases::settings);
}

#[test]
#[ignore = "needs $UKIFY_REFERENCE"]
fn plugin() {
    compare("plugin", cases::plugin);
}

#[test]
#[ignore = "needs $UKIFY_REFERENCE"]
fn genkey() {
    compare("genkey", cases::genkey);
}
