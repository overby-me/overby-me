# systemd-boot and the stubs for unified kernel images, under upstream's file names.
{
  lib,
  callPackage,
  cargo,
  lld,
  nushell,
  runCommand,
  rustc,
  # As for ./default.nix. Without those that begin with SBAT_ there is no .sbat, and shim refuses the programs.
  options ? {},
}:
runCommand "oxidized-systemd-boot" {
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [../crates/boot ../crates/boot-efi ../tools/build-efi.nu];
  };
  nativeBuildInputs = [cargo lld nushell rustc];
  env = {SYSTEMD_OPTION_SBAT_DISTRO = "";} // lib.mapAttrs' (name: lib.nameValuePair "SYSTEMD_OPTION_${name}") options;
  meta.platforms = ["x86_64-linux"];
} ''
  export CARGO_HOME=$PWD/home CARGO_TARGET_DIR=$PWD/target
  nu --no-config-file $src/tools/build-efi.nu --sysroot ${callPackage ./uefi-sysroot.nix {}} --out $out --frozen -j $NIX_BUILD_CORES
''
