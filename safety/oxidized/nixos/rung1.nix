# Rung 1: single programs of oxidized-systemd under upstream's PID 1, on a real machine, one at a time.
#
# PID 1, systemd.package and all other units stay upstream's. A component that is enabled here only gets another program into its
# service, so a fault stays in that service, and the previous generation of the system has none of it.
#
#   imports = [/path/to/safety/oxidized/nixos/rung1.nix];
#   services.rustSystemdRung1.resolved.enable = true;
#
# rung1-test.nix boots a machine with all of them.
{
  config,
  lib,
  pkgs,
  ...
}: let
  package = pkgs.oxidized-systemd;

  # By the name of the option: the service, and its command line.
  components = {
    networkd = {
      service = "systemd-networkd";
      command = "${package}/lib/systemd/systemd-networkd";
    };
    resolved = {
      service = "systemd-resolved";
      command = "${package}/lib/systemd/systemd-resolved";
    };
    sysusers = {
      service = "systemd-sysusers";
      command = "${package}/bin/systemd-sysusers";
    };
    timesyncd = {
      service = "systemd-timesyncd";
      command = "${package}/lib/systemd/systemd-timesyncd";
    };
    tmpfiles = {
      service = "systemd-tmpfiles-setup";
      command = "${package}/bin/systemd-tmpfiles --create --remove --boot --exclude-prefix=/dev";
    };
  };
in {
  options.services.rustSystemdRung1 =
    lib.mapAttrs (_: c: {
      enable = lib.mkEnableOption "the program of oxidized-systemd in ${c.service}.service, which has to be in use";
    })
    components;

  config.systemd.services = lib.mkMerge (lib.mapAttrsToList (name: c:
    lib.mkIf config.services.rustSystemdRung1.${name}.enable {
      ${c.service}.serviceConfig.ExecStart = lib.mkForce ["" c.command];
    })
  components);
}
