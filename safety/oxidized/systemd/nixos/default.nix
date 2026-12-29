# Tests of nixpkgs that boot whole NixOS systems, with our package in the place of its systemd. The tests themselves are not changed.
{
  pkgs,
  package,
}: let
  inherit (pkgs) lib;
  withPackage = test:
    test.extendNixOS {
      module = {systemd.package = lib.mkForce package;};
    };
in {
  # What nixpkgs runs for a new version of its systemd, `nixosTests` of our package. See ./run.nu.
  all = lib.mapAttrs (_: withPackage) pkgs.systemd.nixosTests;

  # Checks of the flake. Not all of them, since each is a NixOS to evaluate, up to three gigabytes of memory and twelve for
  # switchTest, whenever somebody checks this repository.
  selection =
    lib.genAttrs (lib.filter (t: t != "") (lib.splitString "\n" (lib.readFile ./tests.txt)))
    (name: withPackage (pkgs.systemd.nixosTests.${name} or pkgs.nixosTests.${name}));
}
