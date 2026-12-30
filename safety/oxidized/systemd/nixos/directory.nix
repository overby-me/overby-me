# Users that only an NSS module of others knows: those of an LDAP server, by way of sssd. The machine is that of nixpkgs' test `sssd-ldap`. Programs that are
# built without a C library cannot load the module, and learn of them from systemd-userdbd.
{
  pkgs,
  package,
}:
pkgs.nixosTests.sssd-ldap.extend {
  modules = [
    ({lib, ...}: {
      name = lib.mkForce "oxidized-systemd-directory";
      nodes.machine = {
        systemd.package = lib.mkForce package;
        services.userdbd.enable = true;
      };
      testScript = lib.mkForce ''
        machine.wait_for_unit("openldap.service")
        machine.wait_for_unit("sssd.service")
        machine.wait_until_succeeds("getent passwd alice")
        machine.fail("grep alice /etc/passwd")

        with subtest("A service runs as such a user"):
            out = machine.succeed("systemd-run --wait --pipe -p User=alice id -un").strip()
            assert out == "alice", out
            out = machine.succeed("systemd-run --wait --pipe -p User=1234 -p StateDirectory=of-alice env").splitlines()
            assert {"USER=alice", "HOME=/home/alice", "LOGNAME=alice"} <= set(out), out
            machine.succeed("test $(stat -c %U /var/lib/of-alice) = alice")

        with subtest("Files get their owner"):
            machine.succeed("echo 'd /run/of-alice 0700 alice - -' | systemd-tmpfiles --create -; test $(stat -c %u /run/of-alice) = 1234")

        with subtest("The database of users has them"):
            out = machine.succeed("userdbctl user alice")
            assert "/home/alice" in out, out
            machine.succeed("userdbctl user 1234 | grep alice")

        with subtest("A login gets a session and a user manager"):
            machine.wait_until_tty_matches("1", "login: ")
            machine.send_chars("alice\n")
            machine.wait_until_tty_matches("1", "Password: ")
            machine.send_chars("foobar\n")
            machine.wait_until_succeeds("loginctl --no-legend list-sessions | grep 'alice.*seat0'")
            machine.wait_until_succeeds("systemctl is-active user@1234.service")
            machine.succeed("systemctl --user -M alice@ is-active basic.target")
            machine.succeed("ps -o user= -p $(systemctl show -P MainPID user@1234) | grep alice")
            machine.succeed("journalctl _UID=1234 -n 1; busctl --no-legend list | grep alice")
      '';
    })
  ];
}
