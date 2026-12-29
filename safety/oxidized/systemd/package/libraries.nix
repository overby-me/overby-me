# libsystemd.so.0 and libudev.so.1, for the programs of others. Laid out like `systemdLibs` of nixpkgs, whose headers these are.
#
# To let the programs of a NixOS configuration use them without compiling anything again:
#
#   system.replaceDependencies.replacements = [
#     {
#       oldDependency = pkgs.systemdLibs;
#       newDependency = inputs.overby-me.packages.x86_64-linux.oxidized-systemd-libs;
#     }
#   ];
{
  lib,
  rustPlatform,
  nushell,
  systemdLibs,
  # By the names in crates/sd-basic/src/config.rs. Without any it is what upstream has, with the prefix /usr.
  options ? {
    PREFIX = placeholder "out";
    DEFAULT_PATH = "${placeholder "out"}/bin/";
  },
}:
rustPlatform.buildRustPackage {
  # `system.replaceDependencies` wants a name that is as long as the one of nixpkgs.
  pname = "oxidized-systemd-lib";
  inherit (systemdLibs) version;
  outputs = ["out" "dev"];

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../crates
      ../tools/build-c-libraries.nu
      ../tools/check-symbols.nu
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;
  auditable = false;

  nativeBuildInputs = [nushell];
  env =
    lib.mapAttrs' (name: lib.nameValuePair "SYSTEMD_OPTION_${name}") options
    # By this cargo chooses the crates, see sd_basic::config.
    // lib.optionalAttrs (options.CRYPTO or "library" == "rust") {RUSTFLAGS = "--cfg crypto_in_rust";};

  buildPhase = ''
    runHook preBuild
    export CARGO_TARGET_DIR=$PWD/target
    nu --no-config-file tools/build-c-libraries.nu --out lib --frozen -j $NIX_BUILD_CORES
    runHook postBuild
  '';

  # Tests need more than the sandbox has, see ../unit-tests and ../c-tests.
  doCheck = false;

  installPhase = ''
    runHook preInstall
    mkdir -p $out
    cp -r --no-dereference lib $out/lib
    cp -r --no-preserve=mode ${systemdLibs.dev} $dev
    { grep -rlF -e ${systemdLibs} -e ${systemdLibs.dev} $dev || true; } | while read -r file; do
      substituteInPlace "$file" --replace-quiet ${systemdLibs.dev} $dev --replace-quiet ${systemdLibs} $out
    done
    runHook postInstall
  '';

  # The linker has written the version script's names, and stripping has to leave them.
  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    for library in libsystemd.so.0 libudev.so.1; do
      name=''${library%%.*}
      nu --no-config-file tools/check-symbols.nu $out/lib/$library crates/$name/$name.sym
      needed=$(patchelf --print-needed $out/lib/$library | grep -vE '^(libc|libm|ld-linux-[a-z0-9-]+)\.so\.[0-9]+$' || true)
      if [ -n "$needed" ]; then
        echo "$library needs more than libc: $needed"
        exit 1
      fi
    done
    runHook postInstallCheck
  '';

  disallowedReferences = [systemdLibs systemdLibs.dev];

  meta = {
    description = "libsystemd and libudev, rewritten in Rust";
    homepage = "https://tangled.org/overby.me/overby.me/tree/main/safety/oxidized/systemd";
    license = lib.licenses.lgpl21Plus;
    maintainers = with lib.maintainers; [overby-me];
    platforms = ["x86_64-linux"];
    pkgConfigModules = ["libsystemd" "libudev"];
  };
}
