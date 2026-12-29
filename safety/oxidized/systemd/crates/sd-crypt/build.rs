//! `$SYSTEMD_OPTION_CRYPTSETUP=rust` has programs use this crate instead of libcryptsetup. Here it only decides about tests/compare.rs, which
//! needs the binding to the library.

fn main() {
    println!("cargo:rerun-if-env-changed=SYSTEMD_OPTION_CRYPTSETUP");
    if std::env::var("SYSTEMD_OPTION_CRYPTSETUP").is_ok_and(|v| v == "rust") {
        println!("cargo:rustc-cfg=cryptsetup_in_rust");
    }
}
