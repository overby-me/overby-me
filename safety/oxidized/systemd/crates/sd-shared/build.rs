//! `$SYSTEMD_OPTION_CRYPTSETUP=rust` has `cryptsetup_util` use `sd-crypt` instead of libcryptsetup. Without it nothing refers to that crate, so
//! it does not get into any program.

fn main() {
    println!("cargo:rerun-if-env-changed=SYSTEMD_OPTION_CRYPTSETUP");
    if std::env::var("SYSTEMD_OPTION_CRYPTSETUP").is_ok_and(|v| v == "rust") {
        println!("cargo:rustc-cfg=cryptsetup_in_rust");
    }
}
