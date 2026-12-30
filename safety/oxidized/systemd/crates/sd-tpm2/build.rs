//! `$SYSTEMD_OPTION_DRIVERS=process` has systemd-driver-host load the drivers that are in C. Without anything that refers to `sd-driver-loader` it does
//! not get into any other program.

fn main() {
    println!("cargo:rerun-if-env-changed=SYSTEMD_OPTION_DRIVERS");
    if std::env::var("SYSTEMD_OPTION_DRIVERS").is_ok_and(|v| v == "process") {
        println!("cargo:rustc-cfg=driver_host");
    }
}
