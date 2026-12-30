fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var_os("CARGO_CFG_LIBC_IN_RUST").is_some() {
        // The C library asks for users that services know with the functions of nss-systemd, if they are there: see src/c_library.rs.
        println!("cargo:rustc-link-arg-bins=-Wl,-u,_nss_systemd_getpwnam_r");
        return;
    }
    // For PAM modules in C this program is libpam.so.0, see docs/ARCHITECTURE.md.
    println!("cargo:rustc-link-arg-bins=-Wl,-soname,libpam.so.0");
    println!("cargo:rustc-link-arg-bins=-Wl,--export-dynamic-symbol=pam_*");
}
