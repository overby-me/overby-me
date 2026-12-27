//! The token plugins of libcryptsetup take over the log settings of the program, see `systemd_share_log_settings()` in
//! crates/sd-shared/src/cryptsetup_util.rs.

fn main() {
    println!(
        "cargo:rustc-link-arg-bin=systemd-cryptenroll=-Wl,--export-dynamic-symbol=systemd_share_log_settings"
    );
}
