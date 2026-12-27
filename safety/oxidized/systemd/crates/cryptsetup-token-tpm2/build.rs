//! libcryptsetup only finds the functions of a plugin with their symbol version, which takes a version script. rustc passes one of its
//! own for a `cdylib`, and not every linker accepts two. It passes none for a program, so this is a program that is linked
//! like a shared library.

fn main() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/cryptsetup-token.sym");
    println!("cargo:rerun-if-changed={script}");
    println!("cargo:rustc-link-arg-bins=-shared");
    println!("cargo:rustc-link-arg-bins=-Wl,--version-script={script}");
    println!("cargo:rustc-link-arg-bins=-Wl,-soname,libcryptsetup-token-systemd-tpm2.so");
    // The destructors of thread local variables do not survive unloading.
    println!("cargo:rustc-link-arg-bins=-Wl,-z,nodelete");
}
