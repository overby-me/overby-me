# Boots a machine with upstream's PID 1 in which all services of ./rung1.nix run our programs.
{pkgs}:
pkgs.testers.nixosTest {
  name = "oxidized-nixos-rung1";

  nodes.machine = {
    imports = [./rung1.nix];

    networking.useNetworkd = true;
    services.resolved.enable = true;
    # Off in virtual machines.
    services.timesyncd.enable = pkgs.lib.mkForce true;
    systemd.sysusers.enable = true;
    systemd.tmpfiles.rules = ["f /run/rung1 0640 root systemd-journal - written by ours"];

    services.rustSystemdRung1 = {
      networkd.enable = true;
      resolved.enable = true;
      sysusers.enable = true;
      timesyncd.enable = true;
      tmpfiles.enable = true;
    };
  };

  testScript = ''
    machine.wait_for_unit("multi-user.target")
    machine.fail("readlink /proc/1/exe | grep oxidized")

    for service in ["networkd", "resolved", "timesyncd"]:
        with subtest(f"systemd-{service} is ours and answers"):
            machine.wait_for_unit(f"systemd-{service}.service")
            machine.succeed(f"readlink /proc/$(systemctl show -P MainPID systemd-{service})/exe | grep oxidized-systemd")
    machine.wait_until_succeeds("networkctl status eth1 | grep -E 'State:.*(routable|configured)'")
    machine.succeed("resolvectl query localhost")
    machine.succeed("timedatectl show-timesync")

    with subtest("systemd-sysusers and systemd-tmpfiles are ours and have worked"):
        for service in ["systemd-sysusers", "systemd-tmpfiles-setup"]:
            machine.succeed(f"systemctl show -P ExecStart {service} | grep oxidized-systemd")
            machine.succeed(f"systemctl show -P ExecMainStatus {service} | grep -x 0")
        machine.succeed("getent passwd systemd-network")
        machine.succeed("stat -c '%a %G' /run/rung1 | grep -x '640 systemd-journal'")

    machine.succeed("test -z \"$(systemctl --failed --plain --no-legend)\"")
  '';
}
