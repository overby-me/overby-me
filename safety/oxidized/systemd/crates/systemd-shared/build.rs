//! How libsystemd-shared is linked.

/// The version of the project, `PROJECT_VERSION` of `sd_basic::build`.
const VERSION: &str = "262";

fn main() {
    // Upstream's -Dshared-lib-tag=. A package that is replaced while its programs run needs one per release: the old programs do not work
    // with the new library, not even if the version is the same.
    println!("cargo:rerun-if-env-changed=SYSTEMD_SHARED_LIB_TAG");
    let tag = std::env::var("SYSTEMD_SHARED_LIB_TAG").unwrap_or_else(|_| VERSION.to_owned());
    println!("cargo:rustc-link-arg=-Wl,-soname,libsystemd-shared-{tag}.so");
    // All symbols are visible to the programs. Without this each use of one in the library itself is looked up by name when a program
    // starts, which doubles the time that takes.
    println!("cargo:rustc-link-arg=-Wl,-Bsymbolic");
    // A tenth of the space for the addresses to adjust, and a table of symbols that glibc does not use.
    println!("cargo:rustc-link-arg=-Wl,-z,pack-relative-relocs");
    println!("cargo:rustc-link-arg=-Wl,--hash-style=gnu");
}
