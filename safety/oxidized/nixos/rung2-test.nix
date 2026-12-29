# Boots a machine with ./rung2.nix: upstream's systemd by default, ours once from the boot menu, and then upstream's again. After that PID 1
# changes from one to the other while the system runs, in both directions.
{pkgs}:
pkgs.testers.nixosTest {
  name = "oxidized-nixos-rung2";

  nodes.machine = {
    imports = [./rung2.nix];

    virtualisation.useBootLoader = true;
    virtualisation.useEFIBoot = true;
    boot.loader.systemd-boot.enable = true;
    boot.loader.efi.canTouchEfiVariables = true;
    system.switch.enable = true;
    environment.systemPackages = [pkgs.nushell];
    environment.etc."faults.nu".source = ./faults.nu;
    # So that it is the same after a restart.
    environment.etc."machine-id".text = "1234567890abcdef1234567890abcdef\n";

    networking.useNetworkd = true;
    services.resolved.enable = true;

    # The connection of the test itself, in which the switch runs.
    systemd.services.backdoor.restartIfChanged = pkgs.lib.mkForce false;

    systemd.services.sleeper = {
      wantedBy = ["multi-user.target"];
      restartIfChanged = false;
      serviceConfig.ExecStart = "${pkgs.coreutils}/bin/sleep infinity";
      serviceConfig.MemoryMax = "100M";
    };
    systemd.timers.later = {
      wantedBy = ["timers.target"];
      timerConfig.OnActiveSec = "10h";
    };
    systemd.services.later.script = "true";
  };

  testScript = ''
    import json

    def is_ours() -> bool:
        return "oxidized-systemd" in machine.succeed("readlink /proc/1/exe")

    def boot():
        machine.wait_for_unit("multi-user.target")
        machine.wait_until_succeeds("systemctl is-system-running | grep -x running")

    machine.start(allow_reboot=True)
    boot()
    assert not is_ours()

    with subtest("Once from the boot menu"):
        entries = json.loads(machine.succeed("bootctl list --json=short"))
        [entry] = [e["id"] for e in entries if "(oxidized-systemd)" in e["title"]]
        machine.execute(f"systemctl reboot --boot-loader-entry={entry}", check_return=False)
        machine.connected = False
        boot()
        assert is_ours()
        machine.succeed("journalctl -b -t systemd | grep 'Running in initrd'")
        # Our journalctl reads what upstream's journald has written.
        assert len(machine.succeed("journalctl --list-boots --output=json | tr '{' '\n' | grep boot_id").splitlines()) == 2
        print(machine.succeed("nu /etc/faults.nu"))

    with subtest("Back by restarting"):
        machine.reboot()
        boot()
        assert not is_ours()
        assert "oxidized-systemd" in machine.succeed("nu /etc/faults.nu --boot=-1")

    def service() -> str:
        return machine.succeed("systemctl show -p MainPID,ActiveEnterTimestampMonotonic,InvocationID,MemoryMax,ControlGroup sleeper")

    def units() -> set[str]:
        return set(machine.succeed("systemctl list-units --plain --no-legend --state=active | cut -d\" \" -f1 | grep -v ^run-").split())

    here = machine.succeed("readlink -f /run/current-system").strip()
    service_before, units_before = service(), units()
    for system, ours in [(f"{here}/specialisation/oxidized-systemd", True), (here, False)] * 2:
        with subtest("While running to " + ("ours" if ours else "upstream")):
            machine.succeed(f"{system}/bin/switch-to-configuration test >&2")
            machine.wait_until_succeeds("systemctl is-system-running | grep -x running")
            assert is_ours() == ours
            assert service() == service_before, f"{service_before}\n{service()}"
            # The switch stops this one, as it is not needed any more.
            assert units_before - units() <= {"systemd-fsck-root.service"}, units_before - units()
            machine.succeed("systemctl restart later.timer; systemd-run --wait true; loginctl; networkctl; resolvectl query localhost")
    machine.succeed("systemctl stop sleeper")
  '';
}
