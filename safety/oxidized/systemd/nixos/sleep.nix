# Sleep, as a laptop does it: what the lid and the power keys start, what inhibitors hold up, hibernation into a swap partition or
# file and back, and suspending until the battery is low. With another systemd in `package` it shows that the test is right about
# what upstream does.
{
  pkgs,
  package,
}: let
  # Keys and a lid, moved by lines such as "KEY_SLEEP 1" in a pipe.
  switches = pkgs.writeText "switches.py" ''
    import os
    from evdev import UInput, ecodes as e

    keys = UInput({e.EV_KEY: [e.KEY_POWER, e.KEY_SLEEP]}, name="test keys")
    lid = UInput({e.EV_SW: [e.SW_LID]}, name="test lid")
    os.mkfifo("/run/switches")
    while True:
        for line in open("/run/switches"):
            name, value = line.split()
            device, kind = (lid, e.EV_SW) if name == "SW_LID" else (keys, e.EV_KEY)
            device.write(kind, getattr(e, name), int(value))
            device.syn()
  '';
in
  pkgs.testers.nixosTest {
    name = "oxidized-systemd-sleep";

    nodes.machine = {
      lib,
      pkgs,
      ...
    }: {
      systemd.package = lib.mkForce package;

      virtualisation = {
        diskSize = 2048;
        emptyDiskImages = [2048];
        # File systems of the host do not survive that it sleeps.
        useNixStoreImage = true;
        sharedDirectories = lib.mkForce {};
        # For the variable that says where the image is.
        useEFIBoot = true;
      };
      swapDevices = lib.mkOverride 0 [
        {
          device = "/dev/vdc";
          options = ["x-systemd.makefs"];
        }
      ];

      # A battery, and a charger whose cable can be pulled.
      boot.kernelModules = ["test_power" "uinput"];
      # PID 1 would go on to feed it after hibernation, and the new QEMU has it bark after a few seconds.
      boot.blacklistedKernelModules = ["iTCO_wdt"];
      systemd.services =
        lib.genAttrs ["systemd-hibernate" "systemd-hybrid-sleep" "systemd-suspend-then-hibernate"] (_: {
          environment.SYSTEMD_LOG_LEVEL = "debug";
        })
        // {
          switches = {
            wantedBy = ["multi-user.target"];
            serviceConfig.ExecStart = "${pkgs.python3.withPackages (p: [p.evdev])}/bin/python3 ${switches}";
          };
        };

      systemd.sleep.settings.Sleep = {
        SuspendEstimationSec = "20s";
        HibernateOnACPower = "no";
      };
      services.logind.settings.Login = {
        InhibitDelayMaxSec = "4s";
        HandlePowerKey = "ignore";
        HandlePowerKeyLongPress = "hibernate";
        HandleLidSwitch = "suspend";
        HandleLidSwitchExternalPower = "ignore";
        # From the last resume to the next look at the lid.
        HoldoffTimeoutSec = "5s";
      };
      # Writes down when it is called. What happens during each nap is in scripts in /run/naps.
      environment.etc."systemd/system-sleep/test".source = pkgs.writeShellScript "test" ''
        PATH=/run/current-system/sw/bin
        echo "$1 $2 $SYSTEMD_SLEEP_ACTION" >>/var/log/sleep-hooks
        nap=$(ls /run/naps | head -n 1)
        if [ "$1 $SYSTEMD_SLEEP_ACTION" = "post suspend" ] && [ -n "$nap" ]; then
          . /run/naps/$nap
          rm /run/naps/$nap
          # The clock that wakes the machine only knows whole seconds. This one resumes so fast that the timer of systemd-sleep is not
          # yet over, which then thinks that somebody has pressed a key.
          sleep 2
        fi
        # The test driver waits for the greeting of a new shell.
        case "$1 $SYSTEMD_SLEEP_ACTION" in
          "post hibernate" | "post hybrid-sleep") systemctl --no-block restart backdoor.service ;;
        esac
      '';
      systemd.tmpfiles.rules = ["d /run/naps"];
    };

    testScript = ''
      import os
      import re
      import time

      MANAGER = "org.freedesktop.login1 /org/freedesktop/login1 org.freedesktop.login1.Manager"
      POWER = "/sys/module/test_power/parameters"
      LOCATION = "/sys/firmware/efi/efivars/HibernateLocation-8cf2644b-4b0b-428f-9387-6d876050dc67"


      def journal(what, needle=None):
          """What is new in the journal, waiting for one line."""
          got = ""
          for _ in range(60):
              got += machine.succeed(f"journalctl --sync; journalctl -q -b -o cat --cursor-file=/run/cursor {what}")
              if needle is None or needle in got:
                  return got
              time.sleep(0.5)
          raise Exception(f"{got}\nhas no '{needle}'")


      def check(text, *needles):
          for needle in needles:
              assert needle in text, f"{text}\nhas no '{needle}'"


      def switch(name, value):
          machine.succeed(f"echo {name} {value} >/run/switches")


      def is_asleep():
          return "suspended" in machine.send_monitor_command("info status")


      def wait_asleep():
          """How long it takes to fall asleep."""
          start = time.monotonic()
          while time.monotonic() - start < 30:
              if is_asleep():
                  return time.monotonic() - start
              time.sleep(0.1)
          raise Exception("does not suspend")


      def wake():
          machine.send_monitor_command("system_wakeup")
          machine.wait_until_succeeds("systemctl show -P ActiveState sleep.target | grep inactive")


      def hooks():
          return machine.succeed("cat /var/log/sleep-hooks; : >/var/log/sleep-hooks").splitlines()


      def boot_id():
          return machine.succeed("cat /proc/sys/kernel/random/boot_id")


      def naps(*scripts):
          for number, script in enumerate(scripts):
              machine.succeed(f"echo '{script}' >/run/naps/{number}")


      def resume():
          """The machine is off. After this start it has to be where it was."""
          machine.wait_for_shutdown()
          machine.start()
          machine.wait_until_succeeds("systemctl show -P ActiveState sleep.target | grep inactive")
          assert boot_id() == boot, "has booted anew"


      def fresh(kernel=""):
          """Boots, and returns the ID of that. The kernel remembers the place of the image until then."""
          machine.crash()
          os.environ["QEMU_KERNEL_PARAMS"] = kernel
          machine.wait_for_unit("multi-user.target")
          machine.wait_until_succeeds("journalctl -b -u systemd-logind | grep 'test lid'")
          machine.succeed("rm -f /run/cursor; : >/var/log/sleep-hooks")
          journal("")
          return boot_id()


      suspends = [f"{when} suspend-then-hibernate suspend" for when in ["pre", "post"]]
      hibernates = [f"{when} suspend-then-hibernate hibernate" for when in ["pre", "post"]]
      boot = fresh()
      for verb in ["Suspend", "Hibernate", "HybridSleep", "SuspendThenHibernate", "Sleep"]:
          assert machine.succeed(f"busctl call {MANAGER} Can{verb}").strip() == 's "yes"', verb

      with subtest("The key for sleep"):
          switch("KEY_SLEEP", 1)
          switch("KEY_SLEEP", 0)
          wait_asleep()
          wake()
          check(journal("", "System returned from sleep operation 'suspend'."), "Suspend key pressed short.", "Suspending...")
          assert hooks() == ["pre suspend suspend", "post suspend suspend"]

      with subtest("The lid, with a charger and without"):
          machine.succeed(f"echo on >{POWER}/ac_online")
          time.sleep(5)
          journal("")
          switch("SW_LID", 1)
          journal("-u systemd-logind", "Lid closed.")
          time.sleep(3)
          assert not is_asleep()
          switch("SW_LID", 0)
          journal("-u systemd-logind", "Lid opened.")
          machine.succeed(f"echo off >{POWER}/ac_online")
          switch("SW_LID", 1)
          wait_asleep()
          # Woken with the lid closed it goes to sleep again.
          machine.send_monitor_command("system_wakeup")
          time.sleep(3)
          assert not is_asleep()
          wait_asleep()
          machine.send_monitor_command("system_wakeup")
          switch("SW_LID", 0)
          journal("-u systemd-logind", "Lid opened.")
          assert len(hooks()) == 4

      with subtest("A program that wants to save something first"):
          # One that does not end in time, and one that does.
          for command, least, most in [("sleep infinity", 4, 9), ("busctl wait /org/freedesktop/login1 org.freedesktop.login1.Manager PrepareForSleep", 0, 3)]:
              machine.succeed(f"systemd-run --unit=editor -E PATH systemd-inhibit --what=sleep --mode=delay --who=editor --why=Saving {command}")
              machine.wait_until_succeeds("systemd-inhibit --list | grep -E 'editor +0 +root +[0-9]+ +systemd-inhibit +sleep +Saving +delay'")
              journal("")
              machine.succeed("systemctl suspend")
              took = wait_asleep()
              assert least <= took <= most, f"{took} s for {command}"
              wake()
              messages = journal("-u systemd-logind", "Operation 'suspend' finished.")
              assert ("but inhibitor timeout is reached" in messages) == (least > 0), messages
              machine.succeed("systemctl stop editor || true")

      with subtest("A program that must not be interrupted"):
          machine.succeed("systemd-run --unit=burner -E PATH systemd-inhibit --what=sleep --mode=block --who=burner --why='A disc is being burned' sleep infinity")
          machine.wait_until_succeeds("systemd-inhibit --list | grep burner")
          status, out = machine.execute("systemctl suspend --check-inhibitors=yes 2>&1")
          assert status == 1, out
          check(out, 'Operation inhibited by "burner" (PID ', '"systemd-inhibit"', ', user root), reason is "A disc is being burned".', "Please retry operation after closing inhibitors and logging out other users.")
          journal("")
          switch("KEY_SLEEP", 1)
          switch("KEY_SLEEP", 0)
          check(journal("-u systemd-logind", "Refusing suspend operation"), "sleep is inhibited by UID 0/root, PID ")
          assert not is_asleep()
          # The lid does not ask.
          switch("SW_LID", 1)
          wait_asleep()
          machine.send_monitor_command("system_wakeup")
          switch("SW_LID", 0)
          journal("-u systemd-logind", "Lid opened.")
          machine.succeed("systemctl stop burner")
          hooks()

      with subtest("Into a swap partition and back"):
          machine.succeed("echo here >/run/memory")
          journal("")
          machine.succeed("systemctl hibernate")
          resume()
          machine.succeed("grep here /run/memory")
          check(journal("-u systemd-hibernate", "Deactivated successfully"), "Set EFI variable HibernateLocation to '{", "System returned from sleep operation 'hibernate'.")
          machine.fail(f"ls {LOCATION}")
          assert hooks() == ["pre hibernate hibernate", "post hibernate hibernate"]

      with subtest("Hybrid sleep, and the battery is taken out"):
          machine.succeed("systemctl hybrid-sleep")
          wait_asleep()
          machine.connected = False
          wake()
          machine.succeed("systemctl hybrid-sleep")
          wait_asleep()
          machine.crash()
          resume()
          assert hooks() == ["pre hybrid-sleep hybrid-sleep", "post hybrid-sleep hybrid-sleep"] * 2

      with subtest("Suspended until the battery is nearly empty"):
          machine.succeed(f"echo off >{POWER}/ac_online; echo 7 >{POWER}/battery_capacity")
          naps(f"echo 6 >{POWER}/battery_capacity", f"echo 5 >{POWER}/battery_capacity")
          journal("")
          machine.succeed("systemctl suspend-then-hibernate")
          resume()
          messages = journal("-u systemd-suspend-then-hibernate", "Deactivated successfully")
          alarms = [int(s) for s in re.findall(r"Set timerfd wake alarm for (\d+)s", messages)]
          assert alarms == [20, 20], messages
          rate = int(machine.succeed("cat /var/lib/systemd/sleep/battery_discharge_percentage_rate_per_hour").split()[1])
          assert 100 < rate < 199, rate
          check(messages, "Attempting to estimate battery discharge rate after wakeup from", "Attempting to hibernate", "System returned from sleep operation 'suspend-then-hibernate'.")
          assert hooks() == suspends * 2 + hibernates

      with subtest("With a charger until that is unplugged"):
          machine.succeed(f"echo 90 >{POWER}/battery_capacity; echo on >{POWER}/ac_online")
          machine.succeed("mkdir -p /run/systemd/sleep.conf.d; printf '[Sleep]\\nHibernateDelaySec=10s\\n' >/run/systemd/sleep.conf.d/delay.conf")
          naps("true", f"echo off >{POWER}/ac_online")
          machine.succeed("systemctl suspend-then-hibernate")
          resume()
          assert hooks() == suspends * 2 + hibernates

      with subtest("No place for the image after all"):
          naps("swapoff -a")
          machine.succeed(f"echo off >{POWER}/ac_online")
          journal("")
          machine.succeed("systemctl suspend-then-hibernate")
          wait_asleep()
          time.sleep(15)
          assert is_asleep()
          wake()
          check(journal("-u systemd-suspend-then-hibernate", "Deactivated successfully"), "Couldn't hibernate, will try to suspend again.")
          assert hooks() == suspends + [f"{when} suspend-then-hibernate suspend-after-failed-hibernate" for when in ["pre", "post"]]
          assert machine.succeed(f"busctl call {MANAGER} CanHibernate").strip() == 's "na"'

      with subtest("Into a swap file and back"):
          boot = fresh()
          machine.succeed("swapoff -a; dd if=/dev/zero of=/swap bs=1M count=1200 status=none; chmod 600 /swap; mkswap /swap; swapon /swap")
          journal("")
          machine.succeed("systemctl hibernate")
          resume()
          check(journal("-u systemd-hibernate", "Deactivated successfully"), "Set EFI variable HibernateLocation to '{")
          hooks()

      with subtest("An image that nobody wants"):
          machine.succeed("systemctl hibernate")
          machine.wait_for_shutdown()
          assert fresh("noresume") != boot
          machine.wait_until_fails(f"ls {LOCATION}")
          check(machine.succeed("journalctl -b -u systemd-hibernate-clear"), "Successfully cleared HibernateLocation EFI variable")

      with subtest("The key for the power, held down"):
          boot = fresh("resume=/dev/vdc")
          journal("")
          switch("KEY_POWER", 1)
          resume()
          messages = journal("", "System returned from sleep operation 'hibernate'.")
          check(messages, "Power key pressed long.", "Hibernating...")
          assert hooks() == ["pre hibernate hibernate", "post hibernate hibernate"]
          switch("KEY_POWER", 0)
    '';
  }
