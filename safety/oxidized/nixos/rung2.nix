# Rung 2: oxidized-systemd as a whole, PID 1 and the initrd included, in an entry of its own in the boot menu of a real machine.
#
# The entry that boots by default stays upstream's, so every restart leads back to it, also one after a hang.
#
#   imports = [/path/to/safety/oxidized/nixos/rung2.nix];
#
# Choose `NixOS (oxidized-systemd)` in the menu, or with systemd-boot, for the next start only:
#
#   systemctl reboot --boot-loader-entry=ID    # with the ID that `bootctl list` says for it
#   nu faults.nu                               # what went wrong since
#
# rung2-test.nix does this in a virtual machine.
{
  lib,
  pkgs,
  ...
}: {
  specialisation.oxidized-systemd.configuration = {
    systemd.package = lib.mkForce pkgs.oxidized-systemd;
    system.nixos.tags = ["oxidized-systemd"];
  };
}
