fn main() {
    // For PAM modules in C this program is libpam.so.0, see docs/ARCHITECTURE.md.
    println!("cargo:rustc-link-arg-bins=-Wl,-soname,libpam.so.0");
    println!("cargo:rustc-link-arg-bins=-Wl,--export-dynamic-symbol=pam_*");
    println!("cargo:rerun-if-changed=build.rs");
}
