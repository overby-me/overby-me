# What logind does for graphical sessions: it opens graphics cards, input and hidraw devices for them, and takes these away from a
# session that goes to the background. On one seat with virtual terminals, and on one without. With another systemd in `package` it
# shows that the test is right about what upstream does.
{
  pkgs,
  package,
}: let
  python = pkgs.python3.withPackages (p: [p.evdev p.jeepney]);

  # A keyboard for each seat, and a device that is a hidraw device only. When /run/unplug is there those of the first seat go away.
  devices = pkgs.writeText "devices.py" ''
    import os
    import struct
    import time
    from evdev import UInput

    keyboards = [UInput(name="keyboard of seat0"), UInput(name="keyboard of seat1")]
    # One report of eight bytes, on a page for vendors.
    report = bytes.fromhex("0600ff0901a101150026ff0075089508090181 02c0")
    UHID_DESTROY, UHID_CREATE2 = 1, 11
    uhid = os.open("/dev/uhid", os.O_RDWR)
    request = struct.pack("<I128s64s64sHHIIII4096s", UHID_CREATE2, b"gadget", b"", b"", len(report), 3, 0x1234, 0x5678, 0, 0, report)
    os.write(uhid, request)
    while not os.path.exists("/run/unplug"):
        time.sleep(0.2)
    os.write(uhid, struct.pack("<I", UHID_DESTROY))
    keyboards[0].close()
    time.sleep(1000000)
  '';

  # A compositor without pictures. It takes the devices, and writes down what logind says about them, and if they can be used.
  compositor = pkgs.writeText "compositor.py" ''
    import errno
    import fcntl
    import os
    import sys
    from jeepney import DBusAddress, HeaderFields, MessageType, new_method_call
    from jeepney.io.blocking import open_dbus_connection

    session = DBusAddress("/org/freedesktop/login1/session/auto", "org.freedesktop.login1", "org.freedesktop.login1.Session")
    bus = open_dbus_connection(bus="SYSTEM", enable_fds=True)


    def say(*words):
        print(*words, flush=True)


    def call(method, signature="", *body):
        reply = bus.send_and_get_reply(new_method_call(session, method, signature, body))
        if reply.header.message_type == MessageType.error:
            say(f"{method}: {reply.body[0]}")
            sys.exit(1)
        return reply.body


    def access(kind, fd):
        # DRM_IOCTL_AUTH_MAGIC, EVIOCGVERSION, HIDIOCGRDESCSIZE
        request = {"card": 0x40046411, "event": 0x80044501, "hidraw": 0x80044801}[kind]
        try:
            fcntl.ioctl(fd, request, bytes(4))
        except OSError as e:
            # Only the master of a card is told that there is no client 0.
            if e.errno != errno.EINVAL:
                return errno.errorcode[e.errno]
        return "usable"


    call("TakeControl", "b", False)
    kinds, fds = {}, {}
    for path in sys.argv[1:]:
        number = os.stat(path).st_rdev
        key = (os.major(number), os.minor(number))
        kinds[key] = os.path.basename(os.path.realpath(path)).rstrip("0123456789")
        fd, inactive = call("TakeDevice", "uu", *key)
        fds[key] = fd.to_raw_fd()
        say("take", kinds[key], "inactive" if inactive else "active", access(kinds[key], fds[key]))
    say("ready")
    while True:
        m = bus.receive()
        member = m.header.fields.get(HeaderFields.member)
        if member == "PauseDevice":
            *key, what = m.body
            if what == "pause":
                call("PauseDeviceComplete", "uu", *key)
        elif member == "ResumeDevice":
            *key, fd = m.body
            what = "resume"
            fds[tuple(key)] = fd.to_raw_fd()
        else:
            continue
        say(what, kinds[tuple(key)], access(kinds[tuple(key)], fds[tuple(key)]))
  '';
in
  pkgs.testers.nixosTest {
    name = "oxidized-systemd-graphics";

    nodes.machine = {lib, ...}: {
      systemd.package = lib.mkForce package;

      virtualisation.qemu.options = ["-vga none" "-device virtio-gpu-pci,addr=0x10" "-device virtio-gpu-pci,addr=0x11"];
      boot.kernelModules = ["uinput" "uhid"];
      services.udev.extraRules = ''
        SUBSYSTEM=="input", ATTRS{name}=="keyboard of seat1", ENV{ID_SEAT}="seat1"
        SUBSYSTEM=="input", KERNEL=="event*", ATTRS{name}=="keyboard of seat0", SYMLINK+="input/keyboard0"
        SUBSYSTEM=="input", KERNEL=="event*", ATTRS{name}=="keyboard of seat1", SYMLINK+="input/keyboard1"
        SUBSYSTEM=="hidraw", KERNELS=="0003:1234:5678.*", SYMLINK+="gadget"
        SUBSYSTEM=="drm", KERNELS=="0000:00:11.0", ENV{ID_SEAT}="seat1"
        SUBSYSTEM=="pci", KERNEL=="0000:00:11.0", ENV{ID_SEAT}="seat1"
        SUBSYSTEM=="drm", KERNEL=="card*", KERNELS=="0000:00:10.0", SYMLINK+="dri/first"
        SUBSYSTEM=="drm", KERNEL=="card*", KERNELS=="0000:00:11.0", SYMLINK+="dri/second"
      '';
      users.users = lib.genAttrs ["alice" "bob"] (_: {isNormalUser = true;});

      systemd.services = let
        session = user: environment: serviceConfig: {
          inherit environment;
          serviceConfig =
            {
              User = user;
              PAMName = "login";
              StandardOutput = "append:/run/%N.log";
              StandardError = "journal";
            }
            // serviceConfig;
        };
        first = "/dev/dri/first /dev/input/keyboard0 /dev/gadget";
        second = "/dev/dri/second /dev/input/keyboard1";
        # Beyond those on which logind starts a getty.
        onTerminal = user: tty: program:
          session user {XDG_SESSION_TYPE = "wayland";} {
            StandardInput = "tty";
            TTYPath = "/dev/${tty}";
            ExecStart = program;
          };
        onSeat1 = user:
          session user {
            XDG_SESSION_TYPE = "wayland";
            XDG_SEAT = "seat1";
          } {ExecStart = "${python}/bin/python3 ${compositor} ${second}";};
      in {
        devices = {
          wantedBy = ["multi-user.target"];
          serviceConfig.ExecStart = "${python}/bin/python3 ${devices}";
        };
        alice0 = onTerminal "alice" "tty7" "${python}/bin/python3 ${compositor} ${first}";
        bob0 = onTerminal "bob" "tty8" "${python}/bin/python3 ${compositor} ${first}";
        alice1 = onSeat1 "alice";
        bob1 = onSeat1 "bob";
      };
    };

    testScript = ''
      import time


      def heard(unit, *expected):
          """What the compositor has written since the last time, sorted: the order of the devices is no promise."""
          for _ in range(50):
              # Not even the file is there right after the start.
              got = sorted(machine.succeed(f"cat /run/{unit}.log || true").splitlines())
              if len(got) >= len(expected):
                  break
              time.sleep(0.2)
          machine.succeed(f"truncate -s 0 /run/{unit}.log")
          assert got == sorted(expected), f"{unit}: {got}"


      def session(unit):
          """The session that a service has opened."""
          return machine.succeed(f"sed 's/.*session-//; s/.scope$//' /proc/$(systemctl show -P MainPID {unit})/cgroup").strip()


      ALL = ["card", "event", "hidraw"]
      machine.wait_for_unit("multi-user.target")
      machine.wait_until_succeeds("test -e /dev/gadget -a -e /dev/input/keyboard0 -a -e /dev/input/keyboard1")
      machine.succeed("loginctl seat-status seat0 >&2; loginctl seat-status seat1 >&2; ls -l /dev/dri >&2")

      with subtest("The session in the foreground may use its devices"):
          machine.succeed("chvt 7; systemctl start alice0")
          heard("alice0", *[f"take {d} active usable" for d in ALL], "ready")

      with subtest("One in the background may not"):
          machine.succeed("systemctl start bob0")
          heard("bob0", "take card inactive EACCES", "take event inactive ENODEV", "take hidraw inactive ENODEV", "ready")

      with subtest("Changing between them"):
          alice, bob = session("alice0"), session("bob0")
          gone = ["force card EACCES", "force event ENODEV", "force hidraw ENODEV"]
          back = [f"resume {d} usable" for d in ALL]
          machine.succeed(f"loginctl activate {bob}")
          heard("alice0", *gone)
          heard("bob0", *back)
          machine.succeed(f"loginctl activate {alice}")
          heard("alice0", *back)
          heard("bob0", *gone)
          # The kernel does not look at the keyboard any more. This is what a compositor calls for Ctrl+Alt+F8.
          machine.succeed("busctl call org.freedesktop.login1 /org/freedesktop/login1/seat/seat0 org.freedesktop.login1.Seat SwitchTo u 8")
          heard("alice0", *gone)
          heard("bob0", *back)

      with subtest("logind crashes, and the next one knows the devices"):
          pid = machine.succeed("systemctl show -P MainPID systemd-logind").strip()
          machine.succeed("systemctl kill --signal=KILL systemd-logind")
          machine.wait_until_succeeds(f"systemctl is-active systemd-logind && test $(systemctl show -P MainPID systemd-logind) != {pid}")
          # PID 1 has kept the card. It does not have what was opened anew for the last switch, so that is done once more.
          heard("bob0", "resume event usable", "resume hidraw usable")
          machine.succeed(f"loginctl activate {alice}")
          heard("alice0", *back)
          heard("bob0", *gone)

      with subtest("Devices that are unplugged"):
          machine.succeed("touch /run/unplug")
          machine.wait_until_fails("ls /dev/gadget /dev/input/keyboard0")
          # logind does not listen for hidraw devices.
          heard("alice0", "gone event ENODEV")
          heard("bob0", "gone event ENODEV")

      with subtest("A seat without terminals"):
          machine.succeed("systemctl start alice1")
          heard("alice1", "take card active usable", "take event active usable", "ready")
          # Whoever comes last is in the foreground here.
          machine.succeed("systemctl start bob1")
          heard("bob1", "take card active usable", "take event active usable", "ready")
          gone = ["force card EACCES", "force event ENODEV"]
          back = ["resume card usable", "resume event usable"]
          heard("alice1", *gone)
          # Upstream means to ask with "pause", and wait. But it asks the session that is to come, which has nothing.
          machine.succeed(f"loginctl activate {session('alice1')}")
          heard("bob1", *gone)
          heard("alice1", *back)
          # The other seat does not notice.
          heard("alice0")
          machine.succeed("systemctl stop alice1")
          heard("bob1")
          machine.succeed(f"loginctl activate {session('bob1')}")
          heard("bob1", *back)
    '';
  }
