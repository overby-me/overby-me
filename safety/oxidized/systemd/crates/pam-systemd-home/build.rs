fn main() {
    // Like upstream: libpam unloads modules, which the destructors of thread local variables do not survive.
    println!("cargo:rustc-cdylib-link-arg=-Wl,-z,nodelete");
    println!("cargo:rerun-if-changed=build.rs");
}
