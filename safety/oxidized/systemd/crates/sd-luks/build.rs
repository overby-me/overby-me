//! examples/libcryptsetup is a program that is linked like a library, see there.

fn main() {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/examples/libcryptsetup/libcryptsetup.sym"
    );
    println!("cargo:rerun-if-changed={script}");
    println!("cargo:rustc-link-arg-examples=-shared");
    println!("cargo:rustc-link-arg-examples=-Wl,--version-script={script}");
    println!("cargo:rustc-link-arg-examples=-Wl,-soname,libcryptsetup.so.12");
}
