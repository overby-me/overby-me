# The library as the linker looks for it. It fits every compiler, since there is nothing of Rust in its interface.
{
  lib,
  nushell,
  rustPlatform,
}:
rustPlatform.buildRustPackage {
  pname = "oxidized-libc";
  version = "0.1.0";

  src = lib.fileset.toSource {
    root = ../.;
    # Without the examples, or whoever takes the library would be built again for each new comparison.
    fileset = lib.fileset.unions [../Cargo.toml ../Cargo.lock ../src];
  };
  cargoLock.lockFile = ../Cargo.lock;
  auditable = false;

  # For thread variables, which every C library has to have.
  env.RUSTC_BOOTSTRAP = 1;
  # They are at a fixed distance from the thread pointer, as in everything that is linked into a program.
  env.RUSTFLAGS = "-Z tls-model=local-exec";

  nativeBuildInputs = [nushell];

  buildPhase = ''
    runHook preBuild
    cargo build --release --frozen --lib --target x86_64-unknown-linux-gnu -j $NIX_BUILD_CORES
    runHook postBuild
  '';
  doCheck = false;

  installPhase = ''
    runHook preInstall
    mkdir -p $out/lib
    # A program may have a function of its own in the place of one of these. But what one file of the archive wants from another stays as it is: for a
    # weak name the linker does not look there, and leaves a call of address 0.
    archive=target/x86_64-unknown-linux-gnu/release/liboxidized_libc.a
    names() { nm --extern-only --format=just-symbols "$@" $archive | grep -v ':$' | sort -u; }
    comm -23 <(names --defined-only) <(names --undefined-only) >weak
    objcopy --weaken-symbols=weak $archive $out/lib/libc.a
    # Whoever links programs with it can check them as well.
    cp ${../tests/check-calls.nu} $out/lib/check-calls.nu
    nu --no-config-file $out/lib/check-calls.nu $out/lib/libc.a
    # What is in other archives with glibc and GCC. Rust's standard library names them all.
    for name in m dl rt pthread util gcc gcc_eh; do
      ar rcs $out/lib/lib$name.a
    done
    runHook postInstall
  '';
  # An archive has nothing that a program does not need.
  dontStrip = true;

  meta = {
    description = "A C library in Rust for static programs in Rust";
    license = with lib.licenses; [mit lgpl21Plus];
    platforms = ["x86_64-linux"];
  };
}
