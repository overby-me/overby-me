//! `$SYSTEMD_OPTION_CRYPTSETUP=rust` has `cryptsetup_util` use `sd-crypt` instead of libcryptsetup. Without it nothing refers to that crate, so
//! it does not get into any program.
//!
//! `$SYSTEMD_OPTION_CRYPTO`: a cfg and not a constant as in `sd_basic::config`, since crates that are not used should not even be linked.

fn main() {
    println!("cargo:rerun-if-env-changed=SYSTEMD_OPTION_CRYPTSETUP");
    if std::env::var("SYSTEMD_OPTION_CRYPTSETUP").is_ok_and(|v| v == "rust") {
        println!("cargo:rustc-cfg=cryptsetup_in_rust");
    }
    println!("cargo::rustc-check-cfg=cfg(crypto_in_rust)");
    println!("cargo::rerun-if-env-changed=SYSTEMD_OPTION_CRYPTO");
    match std::env::var("SYSTEMD_OPTION_CRYPTO").as_deref() {
        Ok("rust") => println!("cargo::rustc-cfg=crypto_in_rust"),
        Ok("library") | Err(_) => {}
        Ok(other) => println!(
            "cargo::error=$SYSTEMD_OPTION_CRYPTO is neither 'library' nor 'rust': '{other}'"
        ),
    }
}
