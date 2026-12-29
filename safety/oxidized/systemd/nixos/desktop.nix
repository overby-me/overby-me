# Two users with a desktop each: a compositor (labwc) that gets the graphics card from logind, and the programs that a desktop starts,
# for which systemd-xdg-autostart-generator writes units. With another systemd in `package` it shows that the test is right about what
# upstream does.
{
  pkgs,
  package,
}: let
  inherit (pkgs) lib;
  # Writes its arguments and where it runs into the home directory.
  report = pkgs.writeShellScriptBin "report" ''
    name=$1; shift
    { pwd; printf '%s\n' "$@"; } >$HOME/started-$name
    exec sleep 1000000
  '';
  entry = settings: {
    text = "[Desktop Entry]\nType=Application\nName=Test\n" + lib.concatStrings (lib.mapAttrsToList (n: v: "${n}=${v}\n") settings);
  };
  entries = {
    plain.Exec = "report plain one \"two words\" %f %% \"a \\\\$HOME of \\\\\"one's own\\\\\"\"";
    here = {
      Exec = "report here";
      OnlyShowIn = "Something;labwc;";
      Path = "/var";
    };
    gnome = {
      Exec = "report gnome";
      OnlyShowIn = "GNOME;";
    };
    elsewhere = {
      Exec = "report elsewhere";
      NotShowIn = "labwc;";
    };
    missing = {
      Exec = "report missing";
      TryExec = "no-such-program";
    };
    hidden.Exec = "report hidden";
    skipped = {
      Exec = "report skipped";
      X-systemd-skip = "true";
    };
  };
in
  pkgs.testers.nixosTest {
    name = "oxidized-systemd-desktop";

    nodes.machine = {
      config,
      pkgs,
      ...
    }: {
      systemd.package = lib.mkForce package;
      # All programs take libsystemd.so.0 and libudev.so.1 from this package, not from the one they were built with.
      systemd.settings.Manager.DefaultEnvironment = "LD_LIBRARY_PATH=${lib.getLib package}/lib";
      systemd.user.settings.Manager.DefaultEnvironment = "LD_LIBRARY_PATH=${lib.getLib package}/lib";

      virtualisation.memorySize = 2048;
      virtualisation.qemu.options = ["-vga none" "-device virtio-gpu-pci"];
      # What the virtual machine in the window boots.
      system.extraSystemBuilderCmds = "ln -s ${config.boot.kernelPackages.kernel}/bzImage $out/kernel-for-the-window";
      hardware.graphics.enable = true;
      # Lets whoever sits there change the terminal.
      security.polkit.enable = true;
      users.users = lib.genAttrs ["alice" "bob"] (_: {
        isNormalUser = true;
        extraGroups = ["video"];
      });
      environment.systemPackages = [
        report
        pkgs.labwc
        pkgs.swaybg
        pkgs.wlrctl
        (pkgs.runCommand "vmspawn" {nativeBuildInputs = [pkgs.makeWrapper];} ''
          makeWrapper ${package}/bin/systemd-vmspawn $out/bin/vmspawn \
            --prefix PATH : ${lib.makeBinPath [pkgs.qemu_kvm pkgs.virtiofsd]} --set XDG_CONFIG_HOME ${pkgs.qemu_kvm}/share
        '')
      ];
      programs.uwsm = {
        enable = true;
        waylandCompositors.labwc = {
          prettyName = "labwc";
          binPath = "/run/current-system/sw/bin/labwc";
        };
      };
      environment.etc = lib.mapAttrs' (name: settings: lib.nameValuePair "xdg/autostart/${name}.desktop" (entry settings)) entries;
      # A red screen for one, a blue one for the other.
      systemd.user.services.background = {
        wantedBy = ["graphical-session.target"];
        after = ["graphical-session.target"];
        script = "exec ${pkgs.swaybg}/bin/swaybg -c $(test $USER = alice && echo '#ff0000' || echo '#0000ff')";
      };

      systemd.services = let
        desktop = user: tty: {
          environment = {
            XDG_SESSION_TYPE = "wayland";
            WLR_RENDERER = "pixman";
            LD_LIBRARY_PATH = "${lib.getLib package}/lib";
          };
          serviceConfig = {
            User = user;
            PAMName = "login";
            StandardInput = "tty";
            StandardOutput = "journal";
            TTYPath = "/dev/${tty}";
            WorkingDirectory = "~";
            ExecStart = "${pkgs.runtimeShell} -l -c 'exec uwsm start -- labwc.desktop'";
          };
        };
      in {
        desktop-alice = desktop "alice" "tty7";
        desktop-bob = desktop "bob" "tty8";
      };
    };

    testScript = ''
      import time


      def color():
          """The middle of the screen."""
          machine.send_monitor_command(f"screendump {machine.state_dir}/screen.ppm")
          time.sleep(1)
          data = open(f"{machine.state_dir}/screen.ppm", "rb").read()
          size, _, pixels = data[3:].split(b"\n", 2)
          width, height = map(int, size.split())
          at = (height // 2 * width + width // 2) * 3
          return pixels[at:at + 3].hex()


      def wait_for_color(wanted):
          for _ in range(40):
              if color() == wanted:
                  return
          raise Exception(f"the screen is {color()}, not {wanted}")


      def session(user):
          return machine.succeed(f"loginctl show-user -P Display {user}").strip()


      machine.wait_for_unit("multi-user.target")
      machine.succeed("install -d -o alice /home/alice/.config /home/alice/.config/autostart; echo -e '[Desktop Entry]\nType=Application\nHidden=true\nExec=report hidden' >/home/alice/.config/autostart/hidden.desktop")

      with subtest("A desktop"):
          machine.succeed("chvt 7; systemctl start desktop-alice")
          wait_for_color("ff0000")

      with subtest("The programs that it starts"):
          machine.wait_until_succeeds("test -e /home/alice/started-plain -a -e /home/alice/started-here")
          def names(command):
              out = machine.succeed(f"systemctl --user --machine=alice@ {command} --no-legend --plain 'app-*@autostart.service'")
              return sorted(line.split("@")[0].removeprefix("app-") for line in out.splitlines())


          # Whether it is for this desktop is a condition of the unit, and what is not to run at all has none.
          assert names("list-unit-files") == ["elsewhere", "gnome", "here", "plain"], names("list-unit-files")
          assert names("list-units --state=running") == ["here", "plain"], names("list-units --state=running")
          assert machine.succeed("cat /home/alice/started-plain").splitlines() == ["/home/alice", "one", "two words", "%", "a \\$HOME of \"one's own\""]
          assert machine.succeed("head -n 1 /home/alice/started-here") == "/var\n"

      with subtest("Whose libraries they use"):
          maps = machine.succeed("grep -Eo '/nix/store/[^ ]*/lib(systemd|udev)[.]so[^ ]*' /proc/[0-9]*/maps /dev/null | sort -u").splitlines()
          assert all(line.split(":")[1].startswith("${lib.getLib package}/lib/") for line in maps), maps
          programs = {machine.succeed(f"cat {line.split('/maps')[0]}/comm").strip() for line in maps}
          assert {"labwc", "polkitd", "dbus-broker-lau"} <= programs, programs

      with subtest("Another one at the same screen, and back"):
          machine.succeed("chvt 8; systemctl start desktop-bob")
          wait_for_color("0000ff")
          machine.wait_until_succeeds("test -e /home/bob/started-hidden")
          machine.succeed(f"loginctl activate {session('alice')}")
          wait_for_color("ff0000")
          # The compositor sees this key, and asks logind.
          machine.send_key("ctrl-alt-f8")
          wait_for_color("0000ff")
          machine.send_key("ctrl-alt-f7")
          wait_for_color("ff0000")

      with subtest("A virtual machine in a window"):
          sw = "/run/current-system/sw/bin"
          as_alice = "systemd-run --user --machine=alice@ --collect -E WAYLAND_DISPLAY=wayland-0"
          machine.succeed(f"install -d -o alice /home/alice/empty; {as_alice} --unit=window {sw}/vmspawn --console=gui --machine=windowed --directory=/home/alice/empty --ram=256M --linux=/run/current-system/kernel-for-the-window")
          machine.wait_until_succeeds(f"{as_alice} --wait --pipe {sw}/wlrctl window find app_id:qemu")
          # The kernel has no root and stops, with its messages on the screen.
          wait_for_color("000000")
          assert "windowed vm" in machine.succeed("machinectl --user --machine=alice@ --no-legend list")
          machine.succeed(f"{as_alice} --wait --pipe {sw}/wlrctl window close app_id:qemu")
          machine.wait_until_fails("systemctl --user --machine=alice@ is-active window")
          wait_for_color("ff0000")
          assert "windowed" not in machine.succeed("machinectl --user --machine=alice@ --no-legend list")

      with subtest("The end of a session"):
          machine.succeed("systemctl stop desktop-alice")
          machine.wait_until_fails("pgrep -u alice sleep")
          machine.succeed("pgrep -u bob sleep")
    '';
  }
