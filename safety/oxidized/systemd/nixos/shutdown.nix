# The machine goes down whatever stands in the way: a disk that does not answer, so that unmounting hangs for ever, a swap that is
# in use, and a PID 1 that has crashed, for which there is a hardware watchdog. With another systemd in `package` it
# shows that the test is right about what upstream does.
{
  pkgs,
  package,
}:
pkgs.testers.nixosTest {
  name = "oxidized-systemd-shutdown";

  nodes.machine = {lib, ...}: {
    systemd.package = lib.mkForce package;

    virtualisation = {
      memorySize = 768;
      emptyDiskImages = [1024 64];
      # The driver has QEMU end instead of a reset.
      qemu.options = ["-device i6300esb" "-action watchdog=reset"];
    };
    swapDevices = lib.mkOverride 0 [
      {
        device = "/dev/vdb";
        options = ["x-systemd.makefs"];
      }
    ];
    boot.kernelModules = ["i6300esb"];
    # The one of the chipset, which would come first.
    boot.blacklistedKernelModules = ["iTCO_wdt"];
    # Not one of the units of the machine, but where the test mounts something.
    systemd.units."stuck.mount.d/timeout.conf".text = "[Mount]\nTimeoutSec=3s\n";
    systemd.settings.Manager = {
      DefaultTimeoutStopSec = "5s";
      RuntimeWatchdogSec = "10s";
      RebootWatchdogSec = "15s";
    };
    # Otherwise all of it happens twice.
    systemd.shutdownRamfs.enable = false;
  };

  testScript = ''
    import datetime as dt


    def poweroff(command, *needles, minutes=3):
        """What the console said until the machine was off."""
        before = len(machine.get_console_log())
        machine.execute(f"{command} >&2 &", check_return=False)
        machine.wait_for_shutdown(timeout=dt.timedelta(minutes=minutes))
        text = machine.get_console_log()[before:]
        for needle in needles:
            assert needle in text, f"{text}\nhas no '{needle}'"
        return text


    def answer(rate):
        """How many bytes the third disk does in a second, 0 for as many as it can."""
        machine.send_monitor_command(f"block_set_io_throttle drive3 {rate} 0 0 0 0 0")


    def stuck():
        """Something that is to be written to a disk that does not answer."""
        machine.succeed("mkfs.ext4 -q /dev/vdc; mkdir -p /stuck; mount /dev/vdc /stuck; sync; head -c 9M /dev/zero >/stuck/file")
        answer(1)


    def watchdog_barks():
        """Waits until the watchdog resets the machine."""
        machine.wait_for_qmp_event(lambda e: e["event"] == "WATCHDOG", timeout=60)
        machine.wait_for_shutdown()


    machine.wait_for_unit("multi-user.target")

    with subtest("PID 1 keeps the watchdog from acting"):
        shown = machine.succeed("systemctl show -p WatchdogDevice -p RuntimeWatchdogUSec -p RebootWatchdogUSec")
        assert shown.split() == ["WatchdogDevice=/dev/watchdog0", "RuntimeWatchdogUSec=10s", "RebootWatchdogUSec=15s"], shown
        machine.succeed("journalctl -b _PID=1 | grep \"Using hardware watchdog /dev/watchdog0: 'i6300ESB timer'\"")
        machine.succeed("sleep 15")

    with subtest("PID 1 crashes, dumps core, and the watchdog ends it"):
        machine.succeed("kill -SEGV 1")
        watchdog_barks()
        caught, dumped, frozen = machine.succeed("journalctl -b -1 -o cat _PID=1").splitlines()[-3:]
        assert caught.startswith("Caught <SEGV> from PID "), caught
        assert dumped.startswith("Caught <SEGV>, dumped core as pid "), dumped
        assert frozen == "Freezing execution.", frozen
        info = machine.succeed("coredumpctl info")
        assert "Unit: init.scope" in info and "Signal: 11 (SEGV)" in info and "(present)" in info, info

    with subtest("A swap that is in use"):
        machine.succeed("systemd-run --wait -p MemoryHigh=64M -E PATH dd if=/dev/zero of=/dev/shm/much bs=1M count=300 status=none")
        used = int(machine.succeed("swapon --show=USED --bytes --noheadings"))
        assert used > 200 * 1024 * 1024, used
        # With one more --force not even this would be tried.
        text = poweroff("systemctl poweroff --force", "systemd-shutdown[1]: Deactivating swap /dev/vdb.", "systemd-shutdown[1]: All swaps deactivated.", "Powering off.")
        assert "panic" not in text, text

    with subtest("A disk that does not answer, and a watchdog"):
        stuck()
        # There is one for restarting only.
        machine.execute("systemctl reboot >&2 &", check_return=False)
        watchdog_barks()

    with subtest("A disk that does not answer for minutes"):
        stuck()
        before = len(machine.get_console_log())
        # Leaves all the work to systemd-shutdown, which waits for each step and then goes on without it.
        machine.execute("systemctl poweroff --force >&2 &", check_return=False)
        for step in ["Syncing filesystems and block devices - timed out", "Remounting '/stuck' timed out"]:
            machine.wait_for_console_text(f"{step}, issuing SIGKILL to PID ", timeout=dt.timedelta(minutes=2))
        answer(0)
        machine.wait_for_shutdown(timeout=dt.timedelta(minutes=2))
        text = machine.get_console_log()[before:]
        assert "systemd-shutdown[1]: Unmounting file systems." in text and "systemd-shutdown[1]: Powering off." in text, text
  '';
}
