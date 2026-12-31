# Boots the configuration of this directory, with systemd in the initrd as well, and looks at what is in use of it.
#
# The tests that nixpkgs has for its systemd run with ours, too: see ../systemd/nixos.
#
# Run with: nix build .#checks.x86_64-linux.oxidized-nixos-boot
{
  pkgs,
  name ? "oxidized-nixos-boot",
  # More for the machine, and what to do with it before it is switched off.
  modules ? [],
  script ? "",
}:
pkgs.testers.nixosTest {
  inherit name;

  nodes.machine = {
    imports =
      [
        ./systemd.nix
        ./sudo.nix
      ]
      ++ modules;

    networking.useNetworkd = true;
    services.resolved.enable = true;
    # Off in virtual machines.
    services.timesyncd.enable = pkgs.lib.mkForce true;

    containers.guest = {
      autoStart = true;
      privateNetwork = true;
      hostAddress = "10.0.0.1";
      localAddress = "10.0.0.2";
      config = {
        # A container does not take over the package of the host, nor its overlays.
        systemd.package = pkgs.oxidized-systemd;
        system.stateVersion = "26.11";
      };
    };

    users.users.alice = {
      isNormalUser = true;
      extraGroups = ["wheel"];
      password = "alice";
    };
    systemd.user.services.hello = {
      wantedBy = ["default.target"];
      serviceConfig.Type = "oneshot";
      serviceConfig.RemainAfterExit = true;
      script = "echo hello from $USER";
    };

    # Things for which upstream's PID 1 loads a library.
    systemd.services.filtered = {
      wantedBy = ["multi-user.target"];
      serviceConfig.LogFilterPatterns = ["(?i)^LOUD \\d++$" "~quiet"];
      script = "echo loud 1; echo quiet 1; exec sleep infinity";
    };

    # `switch-to-configuration switch` restarts what differs, and executes the manager again.
    specialisation.other.configuration = {
      environment.etc."other".text = "other";
      systemd.services.other = {
        wantedBy = ["multi-user.target"];
        script = "exec sleep infinity";
      };
      systemd.settings.Manager.DefaultTimeoutStopSec = "77s";
    };
  };

  testScript = ''
    def is_ours(pid):
        machine.succeed(f"readlink /proc/{pid}/exe | grep oxidized-systemd")

    def is_alone(pid):
        """No library is loaded but libc and what is ours, or none at all if the package has a C library in Rust."""
        files = machine.succeed(f"cut -d/ -f2- /proc/{pid}/maps | grep '\\.so' | sort -u || true").split()
        libraries = {file.split("/")[-1] for file in files}
        if ${
      if pkgs.oxidized-systemd.cLibrary or null != null
      then "True"
      else "False"
    }:
            assert libraries == set(), libraries
            return
        ours = {"libsystemd-shared-262.so"}
        assert ours <= libraries <= ours | {"ld-linux-x86-64.so.2", "libc.so.6", "libgcc_s.so.1", "libm.so.6"}, libraries

    machine.wait_for_unit("multi-user.target")
    is_ours(1)
    machine.succeed("journalctl -b -t systemd | grep 'Running in initrd'")
    assert "running" in machine.wait_until_succeeds("systemctl is-system-running")

    with subtest("The journal goes to the disk without a directory being there for it"):
        machine.wait_until_succeeds("journalctl --header | grep -E \"^File path: /var/log/journal/[0-9a-f]+/system.journal\"")

    with subtest("PID 1 needs no C libraries"):
        machine.wait_for_unit("filtered.service")
        messages = machine.wait_until_succeeds("journalctl -b -o cat _SYSTEMD_UNIT=filtered.service | grep .")
        assert messages == "loud 1\n", messages
        machine.succeed("mkdir -p /mnt; mount -t tmpfs -o _netdev,x-something=else tmpfs /mnt")
        machine.wait_until_succeeds("systemctl show -P Options mnt.mount | grep ',_netdev,x-something=else$'")
        machine.succeed("systemctl show -P After mnt.mount | grep remote-fs-pre.target")
        machine.succeed("umount /mnt")
        machine.wait_until_fails("systemctl is-active mnt.mount")
        is_alone(1)

    with subtest("Daemons"):
        for service in ["journald", "udevd", "logind", "networkd", "resolved", "timesyncd", "oomd"]:
            machine.wait_for_unit(f"systemd-{service}.service")
            is_ours(f"$(systemctl show -P MainPID systemd-{service})")
        machine.wait_until_succeeds("networkctl status eth1 | grep -E 'State:.*routable'")
        machine.succeed("resolvectl query localhost")

    with subtest("A login gets a session and a user manager"):
        machine.wait_until_tty_matches("1", "login: ")
        machine.send_chars("alice\n")
        machine.wait_until_tty_matches("1", "Password: ")
        machine.send_chars("alice\n")
        machine.wait_until_succeeds("loginctl --no-legend list-sessions | grep 'alice.*seat0'")
        machine.wait_for_unit("hello.service", "alice")
        is_ours("$(systemctl show -P MainPID user@$(id -u alice))")
        machine.succeed("journalctl _SYSTEMD_USER_UNIT=hello.service | grep 'hello from alice'")
        machine.send_chars("sudo touch /tmp/by-root\n")
        machine.wait_until_succeeds("stat -c %U /tmp/by-root | grep -x root")

    with subtest("A container boots with ours, too"):
        machine.wait_for_unit("container@guest.service")
        machine.succeed("ping -c 1 10.0.0.2")
        machine.succeed("machinectl --no-legend list | grep guest")
        machine.wait_until_succeeds("nixos-container run guest -- systemctl is-active multi-user.target")
        is_ours("$(machinectl show -P Leader guest)")

    with subtest("Switching to another configuration"):
        before = machine.succeed("systemctl show -P MainPID systemd-logind")
        machine.succeed("/run/current-system/specialisation/other/bin/switch-to-configuration switch")
        machine.wait_for_unit("other.service")
        machine.succeed("systemctl show -P DefaultTimeoutStopUSec | grep '1min 17s'")
        machine.succeed("systemctl daemon-reexec")
        is_ours(1)
        is_alone(1)
        assert before == machine.succeed("systemctl show -P MainPID systemd-logind"), "logind was restarted"
        machine.succeed("loginctl --no-legend list-sessions | grep alice")

    ${script}
    machine.succeed("test -z \"$(systemctl --failed --plain --no-legend)\"")
    machine.shutdown()
  '';
}
