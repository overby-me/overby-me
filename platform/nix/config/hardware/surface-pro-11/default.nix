# Microsoft Surface Pro 11 (Snapdragon X Elite, board "Denali").
#
# Vendored from https://github.com/andre4ik3/nixos-surface-pro-11 (itself based
# on @dwhinham and @jhovold), unmaintained since 2025-09-27 and pinning an
# out-of-tree 6.17.0-rc3. Only the parts with no upstream replacement are kept:
# the devicetrees landed in Linux 7.0 and mainline's surface_aggregator_registry
# matches "microsoft,denali", so linuxPackages_latest boots this machine.
#
# Two fixes on that branch are still ahead of mainline as of 7.3, Wi-Fi rfkill
# and suspend/resume; hardware.nix carries both and says why. Its Wi-Fi MAC
# commit is redundant with networking.nix, and its eDP v1.4+ link rates one has
# since landed in mainline.
{inputs, ...}: {
  imports = [
    ./hardware.nix
    ./firmware.nix
    ./networking.nix
    ./audio.nix
  ];

  # Through an overlay so the sub-modules can take them as plain `pkgs.<name>`.
  nixpkgs.overlays = [
    (final: _prev: {
      firmware-surface-pro-11 = final.callPackage ./pkgs/firmware-surface-pro-11.nix {
        # Not in 26.11, and not via pkgsUnstable, whose overlay the installer lacks.
        inherit (import inputs.nixpkgs-unstable {inherit (final.stdenv.hostPlatform) system;}) qca-swiss-army-knife;
      };
      audio-topology-surface-pro-11 = final.callPackage ./pkgs/audio-topology-surface-pro-11.nix {};
      alsa-ucm-conf-surface-pro-11 = final.callPackage ./pkgs/alsa-ucm-conf-surface-pro-11.nix {};
    })
  ];
}
