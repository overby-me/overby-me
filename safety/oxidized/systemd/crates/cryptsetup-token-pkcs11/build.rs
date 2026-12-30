//! libcryptsetup only finds the functions of a plugin with their symbol version, which takes a version script. rustc passes one of its
//! own for a `cdylib`, and the linker does not accept two. It passes none for a program, so this is a program that is linked
//! like a shared library.

fn main() {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../sd-cryptsetup/cryptsetup-token.sym"
    );
    println!("cargo:rerun-if-changed={script}");
    println!("cargo:rustc-link-arg-bins=-shared");
    println!("cargo:rustc-link-arg-bins=-Wl,-soname,libcryptsetup-token-systemd-pkcs11.so");
    println!("cargo:rustc-link-arg-bins=-Wl,--version-script={script}");
    // Neither the destructors of thread local variables nor the functions for fork() survive unloading.
    println!("cargo:rustc-link-arg-bins=-Wl,-z,nodelete");
}
