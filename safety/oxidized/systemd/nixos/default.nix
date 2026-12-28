# Tests of nixpkgs that boot whole NixOS systems, with our package in the place of its systemd. The tests themselves are not changed.
#
# ./tests.txt is a selection. nixpkgs runs 87 for a new version of systemd (`systemd.nixosTests`), but each is a NixOS to evaluate,
# up to three gigabytes of memory, whenever somebody checks this repository. Not in it, though it would say much: systemd-machinectl,
# which wants systemd-vmspawn, and we have none.
{
  pkgs,
  package,
}: let
  inherit (pkgs) lib;
in
  lib.genAttrs (lib.filter (t: t != "") (lib.splitString "\n" (lib.readFile ./tests.txt))) (name:
    pkgs.nixosTests.${name}.extendNixOS {
      module = {systemd.package = lib.mkForce package;};
    })
