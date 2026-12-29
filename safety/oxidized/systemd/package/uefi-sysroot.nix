# Rust's `core` and `alloc` for programs that run in UEFI. The compiler of nixpkgs can compile for it, but does not bring them along, and
# those that rustup has only work with a compiler that is the same down to the build.
{
  lib,
  runCommand,
  rustc,
  rustPlatform,
}:
runCommand "rust-uefi-sysroot-${rustc.version}" {
  nativeBuildInputs = [rustc];
  # For the features that the library itself is written with.
  env.RUSTC_BOOTSTRAP = 1;
  meta.platforms = ["x86_64-linux"];
} ''
  libraries=$out/lib/rustlib/x86_64-unknown-uefi/lib
  mkdir -p $libraries
  compile() {
    local name=$1 source=$2
    shift 2
    rustc --target x86_64-unknown-uefi --edition 2024 --crate-type rlib --crate-name $name -C metadata=uefi -C opt-level=2 -C panic=abort \
      -C embed-bitcode=yes -Z force-unstable-if-unmarked --cap-lints allow --out-dir $libraries -L $libraries "$@" ${rustPlatform.rustLibSrc}/$source
  }
  compile core core/src/lib.rs
  compile compiler_builtins compiler-builtins/compiler-builtins/src/lib.rs --extern core=$libraries/libcore.rlib \
    ${lib.concatMapStringsSep " " (f: "--cfg 'feature=\"${f}\"'") ["arch" "compiler-builtins" "mem" "unmangled-names"]}
  compile alloc alloc/src/lib.rs --extern core=$libraries/libcore.rlib --extern compiler_builtins=$libraries/libcompiler_builtins.rlib
''
