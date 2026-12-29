# AppArmor: the setting of a service, the condition, and the policy that PID 1 loads before anything runs.
# With another systemd in `package` it shows that the test is right about what upstream does.
{
  pkgs,
  package,
}:
pkgs.testers.nixosTest {
  name = "oxidized-systemd-apparmor";

  nodes.machine = {
    systemd.package = pkgs.lib.mkForce package;
    environment.systemPackages = [pkgs.apparmor-parser];
    security.apparmor.enable = true;
    security.apparmor.policies.confined.profile = ''
      profile confined {
        file,
        capability,
        signal,
        unix,
        deny /srv/secret r,
      }
    '';
    # Not in /etc, where files are links to others.
    systemd.tmpfiles.rules = ["f /srv/secret 0644 - - - secret"];
    # As few rules as possible, since this one is for PID 1.
    environment.etc."early-policy".text = ''
      profile systemd flags=(unconfined) {}
      profile early { file, capability, }
    '';

    systemd.services = let
      service = pkgs.lib.recursiveUpdate {
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
        };
        script = ''
          read -r profile </proc/self/attr/current
          echo "runs as $profile"
          if cat /srv/secret; then echo "has read it"; else echo "was denied"; fi
        '';
      };
    in {
      # NixOS begins with removing all profiles, those of PID 1 as well.
      apparmor.serviceConfig.ExecStartPre = pkgs.lib.mkForce [];

      plain = service {};
      confined = service {serviceConfig.AppArmorProfile = "confined";};
      specifier = service {serviceConfig.AppArmorProfile = "%N-is-missing";};
      ignored = service {serviceConfig.AppArmorProfile = "-is-missing";};
      condition = service {unitConfig.ConditionSecurity = "apparmor";};
    };
  };

  testScript = ''
    def show(unit, *properties):
        return [machine.succeed(f"systemctl show -P {p} {unit}").strip() for p in properties]

    def journal(unit):
        return machine.succeed(f"journalctl --sync; journalctl -b -o cat -u {unit}")

    machine.wait_for_unit("multi-user.target")
    assert "+APPARMOR" in machine.succeed("systemctl --version")

    with subtest("A profile confines a service"):
        machine.succeed("systemctl start plain")
        assert "runs as unconfined" in journal("plain") and "has read it" in journal("plain"), journal("plain")
        machine.succeed("systemctl start confined")
        assert "runs as confined (enforce)" in journal("confined") and "was denied" in journal("confined"), journal("confined")
        assert show("confined", "AppArmorProfile") == ["confined"], show("confined", "AppArmorProfile")

    with subtest("A profile that is missing is an error, unless there is a dash"):
        machine.fail("systemctl start specifier")
        # EXIT_APPARMOR_PROFILE
        assert show("specifier", "Result", "ExecMainStatus") == ["exit-code", "231"], journal("specifier")
        assert "Failed to prepare AppArmor profile change to specifier-is-missing: No such file or directory" in journal("specifier"), journal("specifier")
        machine.succeed("systemctl start ignored")
        assert "runs as unconfined" in journal("ignored"), journal("ignored")

    with subtest("For a program of one's own"):
        out = machine.succeed("systemd-run --wait --pipe -p AppArmorProfile=confined cat /proc/self/attr/current")
        assert "confined (enforce)" in out, out

    with subtest("The condition"):
        machine.succeed("systemctl start condition")
        assert show("condition", "ConditionResult") == ["yes"]
        machine.succeed("systemd-analyze condition 'ConditionSecurity=apparmor'")

    with subtest("The policy of the early boot"):
        assert machine.succeed("cat /proc/1/attr/current").strip() == "unconfined"
        machine.succeed("mkdir -p /etc/apparmor/earlypolicy")
        machine.succeed(
            "apparmor_parser --config-file=/dev/null --skip-kernel-load --write-cache --cache-loc=/etc/apparmor/earlypolicy /etc/early-policy"
        )
        machine.succeed("find /etc/apparmor/earlypolicy -type f | grep early-policy >&2")
        machine.shutdown()
        machine.start()
        machine.wait_for_unit("multi-user.target")
        assert "early (enforce)" in machine.succeed("cat /sys/kernel/security/apparmor/profiles")
        assert machine.succeed("cat /proc/1/attr/current").strip() == "systemd (unconfined)"
        messages = machine.succeed("journalctl -b -o cat _PID=1 + SYSLOG_IDENTIFIER=systemd")
        assert "Successfully loaded all binary profiles from AppArmor early policy cache (/etc/apparmor/earlypolicy/" in messages, messages
        assert "Changed to AppArmor profile systemd." in messages, messages
  '';
}
