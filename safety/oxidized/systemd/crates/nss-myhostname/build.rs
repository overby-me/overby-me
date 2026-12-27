fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // It stays loaded, as glibc may close it while threads still have variables of it.
    println!("cargo:rustc-cdylib-link-arg=-Wl,-z,nodelete,-soname,libnss_myhostname.so.2");
}
