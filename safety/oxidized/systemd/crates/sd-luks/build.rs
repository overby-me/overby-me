//! `$SYSTEMD_OPTION_CRYPTSETUP=rust` has programs use this crate instead of libcryptsetup.

fn main() {
    println!("cargo:rerun-if-env-changed=SYSTEMD_OPTION_CRYPTSETUP");
    if std::env::var("SYSTEMD_OPTION_CRYPTSETUP").is_ok_and(|v| v == "rust") {
        println!("cargo:rustc-cfg=cryptsetup_in_rust");
    }
    // For the plugin in tests/compare/
    println!("cargo:rustc-link-arg-tests=-Wl,--export-dynamic-symbol=mock_token_json_get");
}
