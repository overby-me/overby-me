# Machines from outside: logging in to a container at its console and over ssh, by names that systemd-ssh-proxy knows, the same with a
# virtual machine, and the tools with --host= and --machine=. Then what a virtual machine gets from its host as credentials, and
# systemd-socket-proxyd. With another systemd in `package` it shows that the test is right about what upstream does.
{
  pkgs,
  package,
}: let
  inherit (pkgs) lib;
  inherit (import (pkgs.path + "/nixos/tests/ssh-keys.nix") pkgs) snakeOilEd25519PrivateKey snakeOilEd25519PublicKey;

  ssh = {
    services.openssh = {
      enable = true;
      settings.PermitRootLogin = "yes";
    };
    users.users.root.openssh.authorizedKeys.keys = [snakeOilEd25519PublicKey];
  };

  # The one that systemd-vmspawn boots, as in nixpkgs' test of machinectl.
  virtual =
    (import (pkgs.path + "/nixos/lib/eval-config.nix") {
      system = null;
      modules = [
        ssh
        ({modulesPath, ...}: {
          imports = [
            (modulesPath + "/profiles/minimal.nix")
            (modulesPath + "/profiles/qemu-guest.nix")
          ];
          nixpkgs.pkgs = pkgs;
          systemd.package = lib.mkForce package;
          system.stateVersion = lib.trivial.release;
          boot.initrd.systemd.root = null;
          boot.loader.grub.enable = false;
          networking.useNetworkd = true;
          networking.hostName = "deep-inside";
          fileSystems."/nix/store" = {
            device = "mnt0";
            fsType = "virtiofs";
            neededForBoot = true;
          };
        })
      ];
    })
    .config.system.build.toplevel;

  # Asks each bus for the name of its host, with libsystemd as programs of others do.
  askLibrary = pkgs.writers.writePython3 "ask-library" {flakeIgnore = ["E501"];} ''
    import ctypes
    import os
    import sys

    sd = ctypes.CDLL("${lib.getLib package}/lib/libsystemd.so.0")
    HOSTNAMED = [b"org.freedesktop.hostname1", b"/org/freedesktop/hostname1",
                 b"org.freedesktop.hostname1", b"Hostname"]
    for kind, name in zip(sys.argv[1::2], sys.argv[2::2]):
        bus, answer = ctypes.c_void_p(), ctypes.c_char_p()
        r = sd[f"sd_bus_open_system_{kind}"](ctypes.byref(bus), name.encode())
        if r >= 0:
            r = sd.sd_bus_get_property_string(bus, *HOSTNAMED, None,
                                              ctypes.byref(answer))
        print(kind, name, os.strerror(-r) if r < 0 else answer.value.decode())
  '';
in
  pkgs.testers.nixosTest {
    name = "oxidized-systemd-machines";

    nodes.machine = {pkgs, ...}: {
      imports = [ssh];
      systemd.package = lib.mkForce package;
      systemd.additionalUpstreamSystemUnits = [
        "systemd-nsresourced.socket"
        "systemd-nsresourced.service"
        "systemd-mountfsd.socket"
        "systemd-mountfsd.service"
      ];

      virtualisation = {
        memorySize = 2048;
        additionalPaths = [virtual];
        qemu.options = [
          "-smbios type=11,value=io.systemd.credential:demo.text=hello,value=io.systemd.credential.binary:demo.binary=AAEC/w=="
        ];
      };

      containers.guest = {
        autoStart = true;
        config = {
          imports = [ssh];
          systemd.package = lib.mkForce package;
          system.stateVersion = lib.trivial.release;
          users.users.root.password = "sesame";
        };
      };

      environment.systemPackages = [
        (pkgs.runCommand "vmspawn" {nativeBuildInputs = [pkgs.makeWrapper];} ''
          makeWrapper ${package}/bin/systemd-vmspawn $out/bin/vmspawn \
            --prefix PATH : ${lib.makeBinPath [pkgs.qemu_kvm pkgs.virtiofsd pkgs.openssh]} --prefix XDG_CONFIG_HOME : ${pkgs.qemu_kvm}/share
        '')
      ];
      services.getty.autologinUser = "root";
      programs.ssh.extraConfig = "StrictHostKeyChecking no";

      # Names that only this server knows: one that works, and one whose first address has nobody.
      networking.nameservers = ["127.0.0.1"];
      services.dnsmasq = {
        enable = true;
        resolveLocalQueries = false;
        settings = {
          no-resolv = true;
          listen-address = "127.0.0.1";
          bind-interfaces = true;
          address = ["/web.example/127.0.0.7"];
        };
      };
      systemd.sockets =
        lib.mapAttrs (_: port: {
          wantedBy = ["sockets.target"];
          listenStreams = ["127.0.0.1:${toString port}"];
        }) {
          proxy = 8001;
          proxy-nowhere = 8002;
        };
      systemd.services = let
        proxy = target: {
          serviceConfig = {
            Type = "notify";
            ExecStart = "${package}/lib/systemd/systemd-socket-proxyd ${target}";
            WatchdogSec = "2s";
          };
        };
      in {
        proxy = proxy "web.example:http";
        proxy-nowhere = proxy "missing.example:80";
        web = {
          wantedBy = ["multi-user.target"];
          serviceConfig.ExecStart = "${pkgs.python3}/bin/python3 -m http.server --bind 127.0.0.7 --directory ${pkgs.writeTextDir "index.html" "the page"} 80";
        };
        credentials = {
          serviceConfig.Type = "oneshot";
          serviceConfig.ImportCredential = "demo.*";
          script = "cd $CREDENTIALS_DIRECTORY; for f in *; do echo \"$f: $(od -An -c $f)\"; done";
        };
      };
    };

    testScript = ''
      import time


      def screen(*needles):
          """What stands on the first terminal, when all of these are there."""
          text = ""
          for _ in range(150):
              text = machine.get_tty_text("1")
              if all(n in text for n in needles):
                  return text
              time.sleep(0.2)
          raise Exception(f"{text}\nhas not all of {needles}")


      def remotely(command):
          # ssh must not get the terminal of the test driver, whose mode it changes.
          return machine.succeed(f"({command}) </dev/null 2>/dev/null")


      def ssh(name, command, options=""):
          # The proxy asks the machined of the user first, and gives up without this.
          return remotely(f"XDG_RUNTIME_DIR=/run/user/0 ssh {options} {name} {command}")


      def vmspawn(name):
          return f"systemd-run --unit={name} vmspawn --directory=/var/lib/machines/{name} --bind-ro=/nix/store --ram=512M --linux=${virtual}/kernel --initrd=${virtual}/initrd $(cat ${virtual}/kernel-params) init=${virtual}/init"


      machine.wait_for_unit("multi-user.target")
      machine.succeed("install -Dm600 ${snakeOilEd25519PrivateKey} /root/.ssh/id_ed25519")
      machine.wait_until_succeeds("systemctl -M guest is-active multi-user.target")

      with subtest("At the console of a container"):
          screen("[root@machine:~]#")
          machine.send_chars("clear; machinectl login guest\n")
          screen("Connected to machine guest. Press ^] three times within 1s to exit session.", "guest login:")
          machine.send_chars("root\n")
          screen("Password:")
          machine.send_chars("sesame\n")
          screen("[root@guest:~]#")
          machine.send_chars("cat /proc/sys/kernel/hostname >/inside; tty\n")
          screen("/dev/pts/")
          machine.wait_until_succeeds("grep guest /var/lib/nixos-containers/guest/inside")
          for _ in range(3):
              machine.send_key("ctrl-bracket_right")
          screen("achine guest terminated.")

      with subtest("Restart"):
          before = machine.succeed("cat /proc/$(machinectl show -P Leader guest)/stat | cut -d' ' -f22")
          machine.succeed("machinectl restart guest")
          machine.wait_until_succeeds(f"test $(cat /proc/$(machinectl show -P Leader guest)/stat | cut -d' ' -f22) != {before.strip()} && systemctl -M guest is-active multi-user.target")

      with subtest("Names of containers for ssh"):
          machine.wait_until_succeeds("test -S /run/systemd/nspawn/guest/unix-export/ssh")
          for name in ["machine/guest", "machine%guest", "unix/run/systemd/nspawn/guest/unix-export/ssh"]:
              assert ssh(name, "hostname") == "guest\n", name
          assert ssh(".host", "hostname") == "machine\n"
          machine.fail("XDG_RUNTIME_DIR=/run/user/0 ssh machine/nobody true </dev/null 2>&1")
          machine.fail("env -u XDG_RUNTIME_DIR ssh machine/guest true </dev/null 2>&1")

      with subtest("Names of virtual machines for ssh"):
          machine.succeed(f"mkdir /var/lib/machines/virtual; {vmspawn('virtual')}")
          machine.wait_until_succeeds("machinectl show -P SSHPrivateKeyPath virtual | grep .")
          key = machine.succeed("machinectl show -P SSHPrivateKeyPath virtual").strip()
          machine.wait_until_succeeds(f"XDG_RUNTIME_DIR=/run/user/0 ssh -i {key} machine/virtual true </dev/null 2>&1")
          cid = machine.succeed("machinectl show -P VSockCID virtual").strip()
          for name in ["machine/virtual", f"vsock/{cid}", f"vsock%{cid}"]:
              assert ssh(name, "cat /proc/sys/kernel/hostname", f"-i {key}") == "deep-inside\n", name
          machine.succeed("machinectl poweroff virtual")
          machine.wait_until_fails("machinectl status virtual")

      with subtest("A virtual machine whose files belong to the foreign range"):
          foreign = 2147352576
          machine.succeed("systemctl start systemd-nsresourced.socket systemd-mountfsd.socket")
          machine.succeed(f"install -d -o {foreign} -g {foreign} /var/lib/machines/foreign; {vmspawn('foreign')}")
          machine.wait_until_succeeds("machinectl show -P SSHPrivateKeyPath foreign | grep .")
          key = machine.succeed("machinectl show -P SSHPrivateKeyPath foreign").strip()
          machine.wait_until_succeeds(f"XDG_RUNTIME_DIR=/run/user/0 ssh -i {key} machine/foreign true </dev/null 2>&1")
          assert ssh("machine/foreign", "'touch /mine; chown 1000:100 /mine; stat -c %u /etc/passwd /mine'", f"-i {key}") == "0\n1000\n"
          machine.succeed("machinectl poweroff foreign")
          machine.wait_until_fails("machinectl status foreign")
          owners = machine.succeed("cd /var/lib/machines/foreign; stat -c '%u %g' etc/passwd mine").splitlines()
          assert owners == [f"{foreign} {foreign}", f"{foreign + 1000} {foreign + 100}"], owners

      with subtest("The tools on another host, over ssh"):
          boot = machine.succeed("cat /proc/sys/kernel/random/boot_id").strip().replace("-", "")
          assert remotely("systemctl --host=root@localhost show -P Id dbus.service").strip() in ["dbus.service", "dbus-broker.service"]
          assert boot in remotely("hostnamectl -H localhost --json=short")
          remotely("systemd-run --host=localhost:22 --unit=from-afar --remain-after-exit /run/current-system/sw/bin/true; systemctl is-active from-afar")
          remotely("systemd-run --host=root@localhost:22/guest --unit=inside --remain-after-exit /run/current-system/sw/bin/true; systemctl -M guest is-active inside")
          machine.fail("systemctl is-active inside")
          assert '"guest"' in remotely("hostnamectl -H localhost/guest --json=short")
          machine.fail("systemctl --host=root@localhost:1 is-system-running </dev/null 2>&1")

      with subtest("Programs of others with the library, over ssh and into a container"):
          answers = {
              "remote localhost": "machine",
              "remote root@localhost:22": "machine",
              "remote localhost/guest": "guest",
              "machine .host": "machine",
              "machine guest": "guest",
              "machine nobody": "Host is down",
              "machine -": "Invalid argument",
          }
          said = remotely(f"${askLibrary} {' '.join(answers)}")
          assert said.splitlines() == [f"{name} {answer}" for name, answer in answers.items()], said
          said = remotely("${askLibrary} remote localhost:1")
          assert "machine" not in said, said

      with subtest("systemd-stdio-bridge with a container"):
          bridge = "unixexec:path=/run/current-system/sw/bin/systemd-stdio-bridge,argv1=--machine=guest"
          assert machine.succeed(f"busctl --address={bridge} get-property org.freedesktop.hostname1 /org/freedesktop/hostname1 org.freedesktop.hostname1 Hostname") == 's "guest"\n'
          machine.succeed(f"busctl --address={bridge} list | grep org.freedesktop.systemd1")
          machine.fail("systemd-stdio-bridge --machine=nobody </dev/null")

      with subtest("Credentials from the host of a virtual machine"):

          assert machine.succeed("systemd-creds --system cat demo.text") == "hello"
          machine.succeed("systemctl start credentials")
          out = machine.succeed("journalctl -o cat -u credentials")
          assert "demo.text:    h   e   l   l   o" in out and "demo.binary:   \\0 001 002 377" in out, out

      with subtest("socket-proxyd with names, and its watchdog"):
          assert machine.succeed("curl -s http://127.0.0.1:8001/index.html") == "the page"
          machine.fail("curl -s http://127.0.0.1:8002/")
          machine.succeed("journalctl -o cat -u proxy-nowhere | grep 'Failed to resolve host: '")
          pid = machine.succeed("systemctl show -P MainPID proxy")
          time.sleep(6)
          assert machine.succeed("systemctl show -P MainPID proxy") == pid
          machine.succeed("curl -s http://127.0.0.1:8001/index.html http://127.0.0.1:8001/index.html")
          machine.succeed(f"kill -STOP {pid}")
          machine.wait_until_succeeds("test $(systemctl show -P Result proxy) = watchdog")
          # The next one who knocks starts another.
          assert machine.succeed("curl -s http://127.0.0.1:8001/index.html") == "the page"
    '';
  }
