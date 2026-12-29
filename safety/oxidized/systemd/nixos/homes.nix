# A home directory of systemd-homed on a file server (Samba), whose password is that of the user. With another systemd in `package` it
# shows that the test is right about what upstream does.
{
  pkgs,
  package,
}:
pkgs.testers.nixosTest {
  name = "oxidized-systemd-homes";

  nodes.machine = {
    lib,
    pkgs,
    ...
  }: {
    systemd.package = lib.mkForce package;
    services.homed.enable = true;
    services.userdbd.silenceHighSystemUsers = true;

    services.samba = {
      enable = true;
      settings = {
        global.security = "user";
        homes-of-all = {
          path = "/srv/homes";
          "read only" = "no";
          "valid users" = "keeper";
        };
      };
    };
    users.users.keeper = {
      isSystemUser = true;
      group = "keeper";
    };
    users.groups.keeper = {};
    boot.supportedFilesystems = ["cifs"];
    systemd.tmpfiles.rules = [
      "d /srv/homes 0700 keeper keeper"
      # systemd-homework calls them by these names, which NixOS does not have.
      "L+ /bin/mount - - - - ${pkgs.util-linux}/bin/mount"
      "d /sbin"
      "L+ /sbin/mount.cifs - - - - ${lib.getBin pkgs.cifs-utils}/bin/mount.cifs"
    ];
  };

  testScript = ''
    machine.wait_for_unit("multi-user.target")
    machine.wait_for_open_port(445)
    machine.succeed("printf 'wonderland-9\nwonderland-9\n' | smbpasswd -s -a keeper")

    with subtest("Create"):
        machine.succeed("NEWPASSWORD=wonderland-9 homectl create alice --storage=cifs --cifs-service=//127.0.0.1/homes-of-all/alice --cifs-user-name=keeper --enforce-password-policy=no")
        machine.succeed("test -f /srv/homes/alice/.identity")
        shown = machine.succeed("homectl inspect alice")
        for needle in ["State: inactive", "Storage: cifs", "CIFS Service: //127.0.0.1/homes-of-all/alice", "CIFS User: keeper"]:
            assert needle in shown, shown

    with subtest("Use it"):
        # homectl would ask for another password.
        activate = "busctl call org.freedesktop.home1 /org/freedesktop/home1 org.freedesktop.home1.Manager ActivateHome ss alice"
        said = machine.fail(f"""{activate} '{{"password":["looking-glass"]}}' 2>&1""")
        assert "Password for home alice is incorrect" in said, said

        machine.succeed("printf 'looking-glass\nlooking-glass\n' | smbpasswd -s keeper")
        machine.fail(f"""{activate} '{{"password":["wonderland-9"]}}'""")
        machine.wait_until_succeeds("journalctl -b -u systemd-homed | grep 'Failed to mount home directory, supplied password(s) possibly wrong'")
        # One for the user, the other for the server.
        machine.succeed(f"""{activate} '{{"password":["wonderland-9","looking-glass"]}}'""")
        machine.wait_until_succeeds("journalctl -b -u systemd-homed | grep 'CIFS mount failed with password #1, trying next password'")
        machine.succeed("findmnt -t cifs /home/alice")
        assert machine.succeed("runuser -u alice -- sh -c 'echo tea >/home/alice/cup; stat -c %U /home/alice/cup'") == "alice\n"
        # The end of the only session deactivates it.
        machine.wait_until_succeeds("homectl inspect alice | grep 'State: inactive'")
        machine.fail("ls /home/alice/cup")
        assert machine.succeed("cat /srv/homes/alice/cup") == "tea\n"

    with subtest("Forget it"):
        machine.succeed("homectl remove alice")
        machine.fail("userdbctl user alice")
        # What is on the server stays.
        machine.succeed("ls /srv/homes/alice/cup")
  '';
}
