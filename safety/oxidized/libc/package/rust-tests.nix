# The tests that Rust has for its own library, on this one.
{
  callPackage,
  nushell,
  oxidized-libc ? callPackage ./. {},
  rustc,
  cargo,
  rustPlatform,
  runCommandCC,
}:
runCommandCC "oxidized-libc-rust-tests" {
  nativeBuildInputs = [cargo rustc nushell];
} ''
  export CARGO_BUILD_JOBS=$NIX_BUILD_CORES CARGO_HOME=$TMPDIR/cargo
  nu --no-config-file ${../tests/rust.nu} ${rustPlatform.rustLibSrc} ${oxidized-libc}/lib $PWD | tee $out
''
