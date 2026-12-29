# Radios and batteries. Wifi with networkd next to iwd and to wpa_supplicant, over the air of mac80211_hwsim. Switches for radios that
# keep their position. What a laptop is, by its firmware, and that one with an empty battery does not boot. With another systemd in
# `package` it shows that the test is right about what upstream does.
{
  pkgs,
  package,
}: let
  # SMBIOS table 3 with this type of chassis. QEMU has no option for it.
  chassis = type:
    pkgs.runCommand "chassis-${toString type}" {nativeBuildInputs = [pkgs.python3];} ''
      python3 -c '
      import struct, sys
      body = struct.pack("<BBHBBBBBBBBBIBBBBB", 3, 22, 0x300, 1, ${toString type}, 2, 3, 0, 3, 3, 3, 2, 0, 0, 1, 0, 0, 0)
      sys.stdout.buffer.write(body + b"LENOVO\0None\0PF0ABCDE\0\0")
      ' >$out
    '';
in
  pkgs.testers.nixosTest {
    name = "oxidized-systemd-radios";

    nodes.machine = {
      lib,
      pkgs,
      ...
    }: {
      systemd.package = lib.mkForce package;

      # Not to be recognized as a virtual machine, or else that is the type of the chassis, and the battery is not looked at.
      virtualisation.qemu.options = [
        "-cpu host,-hypervisor,kvm=off"
        "-smbios type=0,vendor=LENOVO,vm=off"
        "-smbios type=1,manufacturer=LENOVO,product=20XW,version=ThinkPad"
        "-smbios type=2,manufacturer=LENOVO"
      ];

      boot.kernelModules = ["test_power" "mac80211_hwsim"];
      boot.extraModprobeConfig = "options mac80211_hwsim radios=3";
      # The first look at the battery is before the root file system.
      boot.initrd.kernelModules = ["test_power"];
      boot.initrd.systemd = {
        additionalUpstreamUnits = ["systemd-battery-check.service"];
        storePaths = ["${package}/lib/systemd/systemd-battery-check"];
        services.systemd-battery-check = {
          wantedBy = ["initrd.target"];
          # A real battery is known by then.
          after = ["systemd-modules-load.service"];
        };
      };

      environment.systemPackages = with pkgs; [iw hostapd];

      networking.useNetworkd = true;
      networking.useDHCP = false;
      systemd.network = {
        wait-online.enable = false;
        netdevs."30-monitor" = {
          netdevConfig = {
            Name = "listener";
            Kind = "wlan";
          };
          wlanConfig = {
            PhysicalDevice = "phy2";
            Type = "monitor";
          };
        };
        networks = {
          "10-iwd-lab" = {
            matchConfig = {
              PermanentMACAddress = "02:00:00:00:01:00";
              SSID = "lab";
            };
            networkConfig.DHCP = "ipv4";
          };
          "10-guests" = {
            matchConfig = {
              WLANInterfaceType = "station";
              SSID = "guests";
            };
            networkConfig.Address = "172.31.0.7/24";
          };
          "10-wpa-lab" = {
            matchConfig = {
              PermanentMACAddress = "02:00:00:00:02:00";
              WLANInterfaceType = "station";
              BSSID = "02:00:00:00:00:00";
            };
            networkConfig = {
              DHCP = "ipv4";
              IgnoreCarrierLoss = "10s";
            };
          };
          "20-elsewhere" = {
            matchConfig.WLANInterfaceType = "station";
            networkConfig = {
              DHCP = "no";
              LinkLocalAddressing = "no";
            };
          };
        };
      };

      networking.wireless.iwd.enable = true;
      environment.etc."wpa_supplicant.conf".text = ''
        network={
          ssid="lab"
          psk="a long secret"
        }
      '';
      systemd.services = {
        # In a network namespace of its own, or else packets to it would not go over the air.
        access-point = {
          wantedBy = ["multi-user.target"];
          path = with pkgs; [iproute2 iw hostapd dnsmasq gnugrep];
          script = ''
            ip netns list | grep -q ^ap || ip netns add ap
            iw phy phy0 set netns name ap || true
            ip -n ap addr replace 192.168.50.1/24 dev wlan0
            ip netns exec ap dnsmasq --conf-file=/dev/null --port=0 --interface=wlan0 --dhcp-range=192.168.50.10,192.168.50.99 --leasefile-ro --pid-file=/run/dnsmasq.pid
            exec ip netns exec ap hostapd ${pkgs.writeText "hostapd.conf" ''
              interface=wlan0
              driver=nl80211
              hw_mode=g
              channel=1
              ssid=lab
              wpa=2
              wpa_key_mgmt=WPA-PSK
              rsn_pairwise=CCMP
              wpa_passphrase=a long secret
              ctrl_interface=/run/hostapd
              bss=wlan0_0
              ssid=guests
            ''}
          '';
        };
        iwd = {
          after = ["access-point.service"];
          serviceConfig.ExecStart = lib.mkForce ["" "${pkgs.iwd}/libexec/iwd --phy=phy1"];
        };
        wpa = {
          wantedBy = ["multi-user.target"];
          after = ["access-point.service"];
          serviceConfig.ExecStart = "${pkgs.wpa_supplicant}/bin/wpa_supplicant -i wlan2 -c /etc/wpa_supplicant.conf";
        };
        systemd-rfkill.environment.SYSTEMD_LOG_LEVEL = "debug";
      };
      systemd.tmpfiles.rules = [
        "d /var/lib/iwd 0700"
        "f /var/lib/iwd/lab.psk 0600 - - - [Security]\\nPassphrase=a long secret\\n"
      ];
    };

    testScript = ''
      import os
      import time

      AP = "02:00:00:00:00:00"


      def firmware(chassis, kernel=""):
          os.environ["QEMU_OPTS"] = f"-smbios file={chassis}"
          os.environ["QEMU_KERNEL_PARAMS"] = kernel


      def status(name, *needles):
          """What networkctl says, when all of these are in it."""
          text = ""
          for _ in range(100):
              text = machine.execute(f"networkctl --no-pager --lines=0 status {name}")[1]
              if all(n in text for n in needles):
                  return text
              time.sleep(0.3)
          raise Exception(f"{text}\nhas not all of {needles}")


      firmware("${chassis 10}")
      machine.wait_for_unit("multi-user.target")

      with subtest("Connected to an access point"):
          # iwd replaces the interface that it finds. The new one gets the name of the old.
          iwd, wpa = "wlan1", "wlan2"
          status(wpa, "10-wpa-lab.network", f"lab ({AP})", "192.168.50.", "routable")
          status(iwd, "10-iwd-lab.network", f"lab ({AP})", "192.168.50.", "routable")
          machine.succeed("iw dev listener info | grep 'type monitor'")

      with subtest("Another network"):
          machine.succeed(f"iwctl station {iwd} connect guests")
          status(iwd, "10-guests.network", "guests (", "172.31.0.7")
          assert "192.168.50." not in machine.succeed(f"ip addr show dev {iwd}")
          machine.succeed(f"iwctl station {iwd} connect lab")
          status(iwd, "10-iwd-lab.network", "192.168.50.")

      with subtest("Out of reach, for a moment and for longer"):
          machine.succeed("ip netns exec ap hostapd_cli -p /run/hostapd deauthenticate 02:00:00:00:02:00")
          machine.wait_until_succeeds("journalctl -b -u systemd-networkd | grep 'wlan2: Lost carrier'")
          for _ in range(6):
              assert "192.168.50." in machine.succeed(f"ip addr show dev {wpa}")
              time.sleep(1)
          status(wpa, "routable")
          assert "192.168.50." not in machine.succeed("systemctl stop access-point; sleep 2; ip addr show dev wlan1")
          assert "192.168.50." in machine.succeed(f"ip addr show dev {wpa}")
          machine.wait_until_fails(f"ip addr show dev {wpa} | grep 192.168.50.")
          status(wpa, "no-carrier (")
          machine.succeed("systemctl start access-point")
          status(wpa, "10-wpa-lab.network", "192.168.50.")

      with subtest("Switched off"):
          machine.succeed("rfkill block wlan")
          machine.wait_until_succeeds("grep -x 1 /var/lib/systemd/rfkill/*wlan")
          status(iwd, "off (configured)")
          print(machine.succeed("head /var/lib/systemd/rfkill/*; rfkill"))
          # A new device of the kind gets the position of the switch.
          machine.succeed("systemctl stop iwd wpa access-point; until test $(systemctl show -P ActiveState systemd-rfkill) = inactive; do sleep 0.5; done")
          machine.succeed("ip netns del ap || true; modprobe -r mac80211_hwsim; modprobe mac80211_hwsim")
          machine.wait_until_succeeds("rfkill --output=SOFT --noheadings | grep -c '^ *blocked' | grep -x 3")
          print(machine.succeed("journalctl -b -o cat -u systemd-rfkill"))

      with subtest("Kept over a reboot"):
          machine.shutdown()
          firmware("${chassis 31}")
          machine.wait_for_unit("multi-user.target")
          machine.wait_until_succeeds("rfkill --output=SOFT --noheadings | grep -c '^ *blocked' | grep -x 3")
          machine.succeed("rfkill unblock wlan")
          machine.wait_until_succeeds("grep -x 0 /var/lib/systemd/rfkill/*wlan")
          # These have given up.
          machine.succeed("systemctl restart access-point wpa")
          status("wlan2", "lab")

      with subtest("What kind of computer it is"):
          machine.fail("systemd-detect-virt")
          print(machine.succeed("hostnamectl"))
          assert machine.succeed("hostnamectl chassis") == "convertible\n"
          machine.succeed("systemctl stop systemd-hostnamed; echo 9 >/run/laptop; mount --bind /run/laptop /sys/class/dmi/id/chassis_type")
          assert machine.succeed("hostnamectl chassis") == "laptop\n"
          # Nothing that says much, so it is what ACPI calls the machine.
          machine.succeed("systemctl stop systemd-hostnamed; echo 1 >/run/laptop; echo 8 >/run/profile; mount --bind /run/profile /sys/firmware/acpi/pm_profile")
          assert machine.succeed("hostnamectl chassis") == "tablet\n"

      with subtest("On battery"):
          parameters = "/sys/module/test_power/parameters"
          machine.succeed("systemd-ac-power && systemd-analyze condition ConditionACPower=true")
          assert machine.succeed("busctl get-property org.freedesktop.login1 /org/freedesktop/login1 org.freedesktop.login1.Manager OnExternalPower") == "b true\n"
          machine.succeed(f"echo off >{parameters}/ac_online; echo 3 >{parameters}/battery_capacity")
          machine.fail("systemd-ac-power")
          machine.succeed("systemd-ac-power --low && systemd-analyze condition ConditionACPower=false")
          assert machine.succeed("busctl get-property org.freedesktop.login1 /org/freedesktop/login1 org.freedesktop.login1.Manager OnExternalPower") == "b false\n"
          # The charger is found in time, and not.
          check = "${package}/lib/systemd/systemd-battery-check 2>&1"
          machine.succeed(f"(sleep 5; echo on >{parameters}/ac_online) >/dev/null 2>&1 &")
          assert "A.C. power restored, continuing" in machine.succeed(check)
          machine.succeed(f"echo off >{parameters}/ac_online")
          status_, out = machine.execute(check)
          print(status_, out)
          assert status_ == 1 and "Battery level critically low, powering off." in out, out

      with subtest("An empty battery at boot"):
          machine.shutdown()
          firmware("${chassis 10}", "test_power.ac_online=off test_power.battery_capacity=2")
          machine.start()
          machine.wait_for_console_text("Battery level critically low. Please connect your charger or the system will power off in 10 seconds.")
          machine.wait_for_shutdown()
          firmware("${chassis 10}", "test_power.ac_online=off test_power.battery_capacity=2 systemd.battery_check=0")
          machine.wait_for_unit("multi-user.target")
          assert machine.succeed("hostnamectl chassis") == "laptop\n"
    '';
  }
