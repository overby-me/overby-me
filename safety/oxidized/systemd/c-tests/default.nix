# The C libraries in virtual machines: each program here with upstream's libraries and with ours, and a NixOS whose programs use ours.
{
  pkgs,
  # For `systemd.package`.
  package,
  # What ../package/libraries.nix builds.
  libraries,
}: let
  inherit (pkgs) lib;
  pristine = import ../upstream/systemd.nix {inherit pkgs;};

  # The packages of nixpkgs that programs get the libraries from.
  replaced = map toString [pkgs.systemdLibs pkgs.systemdMinimal];
  files = {
    libsystemd = "lib/libsystemd.so.0.45.0";
    libudev = "lib/libudev.so.1.7.15";
  };
in {
  # Over all devices, and with uevents. See ./compare.nu.
  compare = pkgs.testers.runNixOSTest {
    name = "oxidized-systemd-c-libraries";
    nodes.machine = {
      systemd.package = package;
      boot.kernelPackages = pkgs.linuxPackages_latest;
      virtualisation = {
        cores = 4;
        memorySize = 4096;
        diskSize = 4096;
      };
      environment.systemPackages = with pkgs; [nushell stdenv.cc util-linux];
    };
    testScript = let
      # With the prefix /usr, like upstream's: sd_path_lookup() returns it.
      ours = libraries.override {options = {};};
    in ''
      machine.wait_for_unit("multi-user.target")
      machine.succeed("udevadm settle")
      machine.succeed("nu --no-config-file ${./.}/journal-data.nu --upstream ${pristine}/usr /tmp/data")
      print(machine.succeed(
          "ALL_DEVICES=1 JOURNAL_DATA=/tmp/data HWDB_BIN=/etc/udev/hwdb.bin DBUS_DAEMON=${pkgs.dbus}/bin/dbus-daemon "
          "nu --no-config-file ${./.}/compare.nu --reference ${pristine}/usr/lib --ours ${ours}/lib "
          "--headers ${pkgs.systemdLibs.dev}/include 2>&1"
      ))
    '';
  };

  # Programs of others that were compiled against upstream's libraries. Ours are mounted over them, so nothing is compiled again.
  programs = pkgs.testers.runNixOSTest {
    name = "oxidized-systemd-c-libraries-programs";
    nodes = let
      common = {
        systemd.package = package;
        # Before PID 1 starts, so that no program ever sees upstream's.
        system.activationScripts.oxidizedLibraries = lib.concatMapStrings (place:
          lib.concatMapStrings (file: ''
            ${pkgs.util-linux}/bin/mount --bind ${libraries}/${file} ${place}/${file}
          '') (lib.attrValues files))
        replaced;

        networking.networkmanager.enable = true;
        hardware.bluetooth.enable = true;
        security.polkit.enable = true;
        security.rtkit.enable = true;
        services = {
          openssh.enable = true;
          pipewire = {
            enable = true;
            alsa.enable = true;
            pulse.enable = true;
          };
          udisks2.enable = true;
          upower.enable = true;
        };
        users.users.alice = {
          isNormalUser = true;
          linger = true;
        };
        environment.systemPackages = with pkgs; [
          (python3.withPackages (ps: [ps.pystemd ps.pyudev ps.systemd-python]))
          libinput
          usbutils
        ];
        virtualisation.memorySize = 2048;
      };
    in {
      broker = {
        imports = [common];
        services.dbus.implementation = "broker";
      };
      daemon = {
        imports = [common];
        services.dbus.implementation = "dbus";
      };
    };
    testScript = ''
      FILES = ${builtins.toJSON files}
      REPLACED = ${builtins.toJSON replaced}

      def programs(machine, name):
          """The programs that have a library loaded."""
          paths = " ".join(f"-e {place}/{FILES[name]}" for place in REPLACED)
          maps = machine.succeed(f"grep -lF {paths} /proc/[0-9]*/maps 2>/dev/null || true").split()
          return sorted({machine.execute(f"cat {m.removesuffix('maps')}comm")[1].strip() for m in maps} - {""})

      start_all()
      for machine in broker, daemon:
          with subtest(f"{machine.name}: the libraries are ours"):
              machine.wait_for_unit("multi-user.target")
              for file in FILES.values():
                  for place in REPLACED:
                      machine.succeed(f"cmp ${libraries}/{file} {place}/{file}")

          with subtest(f"{machine.name}: services"):
              for unit in ["NetworkManager", "sshd", "dbus"]:
                  machine.wait_for_unit(f"{unit}.service")
              # The bus starts these when somebody needs them.
              machine.succeed("systemctl start polkit.service udisks2.service upower.service bluetooth.service")
              machine.wait_for_unit("user@1000.service")
              machine.wait_until_succeeds("nmcli --terse --fields STATE general | grep connected")
              machine.succeed("nmcli device show eth0 >&2")
              machine.succeed("udisksctl status >&2", "upower --enumerate >&2", "loginctl user-status alice >&2")
              machine.succeed("pkcheck --action-id org.freedesktop.login1.reboot --process $$ >&2")

          with subtest(f"{machine.name}: sound in a user session"):
              user = "runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/1000"
              machine.succeed(f"{user} systemctl --user start pipewire.socket pipewire-pulse.socket wireplumber.service")
              machine.wait_until_succeeds(f"{user} pw-cli ls Node >&2")
              machine.succeed(f"{user} systemctl --user is-active wireplumber.service pipewire.service")

          with subtest(f"{machine.name}: devices, buses and the journal"):
              for command in ["lsblk --all --output-all", "findmnt --all", "libinput list-devices", "lsusb"]:
                  machine.succeed(f"{command} >&2")
              machine.succeed("python3 ${./programs.py} >&2")

          with subtest(f"{machine.name}: they really use them"):
              loaded = {name: programs(machine, name) for name in FILES}
              print(f"{machine.name}: {loaded}")
              for name, wanted in {"libsystemd": ["NetworkManager", "dbus", "polkitd", "pipewire"], "libudev": ["NetworkManager", "wireplumber"]}.items():
                  for program in wanted:
                      assert any(program in l for l in loaded[name]), f"{program} does not use {name}"
              # If somebody had another one, this test would say too much.
              found = machine.succeed("grep -hoE '/nix/store/[^ ]*/lib(systemd|udev)[.]so[^ ]*' /proc/[0-9]*/maps 2>/dev/null | sort -u").split()
              # Our package has the same two for whoever links to the systemd of the system.
              others = set(found) - {f"{place}/{file}" for place in [*REPLACED, "${package}"] for file in FILES.values()}
              assert not others, f"other libraries are in use: {others}"

          with subtest(f"{machine.name}: nothing has crashed"):
              machine.fail("coredumpctl --no-pager list >&2")
              machine.fail("journalctl --boot --grep 'panicked|failed assertion|symbol lookup error|undefined symbol' >&2")
              machine.succeed("[ -z \"$(systemctl --failed --no-legend --plain | tee /dev/stderr)\" ]")
    '';
  };
}
