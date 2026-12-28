{pkgs, ...}: {
  # In the initrd as well, whose package is this one by default.
  systemd.package = pkgs.oxidized-systemd;
}
