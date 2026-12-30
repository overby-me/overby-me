fn main() {
    // As in systemd-executor: the test program takes the place of libpam.so.0 for the modules that it loads.
    println!("cargo:rustc-link-arg=-Wl,-soname,libpam.so.0");
    println!("cargo:rustc-link-arg=-Wl,--export-dynamic-symbol=pam_*");
    println!("cargo:rerun-if-changed=build.rs");
}
