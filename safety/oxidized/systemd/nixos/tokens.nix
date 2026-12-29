# A FIDO2 token in a USB port, the CanoKey that QEMU has: enrolled for a disk with a PIN and without, asked for when the disk is
# unlocked, plugged in too late, and as the key to a home directory. With another systemd in `package` it shows that the test is
# right about what upstream does.
{
  pkgs,
  package,
}: let
  setPin = pkgs.writeText "set-pin.py" ''
    from fido2.ctap2 import ClientPin, Ctap2
    from fido2.hid import CtapHidDevice

    ClientPin(Ctap2(next(CtapHidDevice.list_devices()))).set_pin("1234")
  '';
in
  pkgs.testers.runNixOSTest {
    name = "oxidized-systemd-tokens";

    qemu.package = pkgs.qemu_test.override {canokeySupport = true;};

    nodes.machine = {
      lib,
      pkgs,
      ...
    }: {
      systemd.package = lib.mkForce package;

      virtualisation = {
        emptyDiskImages = [128];
        qemu.options = [
          "-device pci-ohci,id=usb-bus"
          "-device canokey,bus=usb-bus.0,file=canokey,id=token"
        ];
      };
      services.homed.enable = true;
      services.userdbd.silenceHighSystemUsers = true;
      environment.systemPackages = with pkgs; [
        cryptsetup
        (python3.withPackages (p: [p.fido2]))
        # What a password agent of a desktop does: answers the question that contains some words.
        (writeShellScriptBin "answer" ''
          for i in $(seq 200); do
            for ask in /run/systemd/ask-password/ask.*; do
              if [ -e "$ask" ] && grep -q "^Message=.*$1" "$ask"; then
                printf %s "$2" | ${package}/lib/systemd/systemd-reply-password 1 "$(sed -n s/^Socket=//p "$ask")"
                exit
              fi
            done
            sleep 0.1
          done
          echo "nobody asks for '$1'" >&2
          exit 1
        '')
      ];
    };

    testScript = ''
      def run(command, *answers, env="", result="exited"):
          """Runs this as a service, while somebody answers its questions, and returns what it says."""
          machine.succeed(f"systemd-run --unit=run --no-block -p Type=oneshot -p RemainAfterExit=yes -E SYSTEMD_LOG_LEVEL=info -E PATH {env} {command}")
          for question, reply in answers:
              machine.succeed(f"answer '{question}' '{reply}'")
          machine.wait_until_succeeds("test $(systemctl show -P SubState run) != start")
          out = machine.succeed("journalctl --sync; journalctl -o cat _SYSTEMD_INVOCATION_ID=$(systemctl show -P InvocationID run)")
          assert machine.succeed("systemctl show -P SubState run").strip() == result, out
          machine.succeed("systemctl stop run; systemctl reset-failed run 2>/dev/null || true")
          return out


      def attach(options, *answers, env="", programs="${package}"):
          """Unlocks the disk like a line in crypttab, looks at it, and locks it again."""
          out = run(f"{programs}/bin/systemd-cryptsetup attach secret /dev/vdb - {options}", *answers, env=env)
          machine.succeed("test $(blkid -s LABEL -o value /dev/mapper/secret) = plain; systemd-cryptsetup detach secret")
          return out


      def check(text, *needles):
          for needle in needles:
              assert needle in text, f"{text}\nhas no '{needle}'"


      machine.wait_for_unit("multi-user.target")

      with subtest("The token is recognized"):
          machine.wait_until_succeeds("udevadm info /dev/hidraw0 | grep ID_FIDO_TOKEN=1")
          info = machine.succeed("udevadm info /dev/hidraw0")
          check(info, "ID_SECURITY_TOKEN=1", ":security-device:", ":uaccess:")
          for program in ["systemd-cryptenroll", "homectl"]:
              out = machine.succeed(f"{program} --fido2-device=list")
              check(out, "/dev/hidraw0")

      with subtest("Enroll"):
          machine.succeed("python3 ${setPin}")
          machine.succeed("echo -n supersecret | cryptsetup luksFormat -q --pbkdf-force-iterations=1000 --pbkdf=pbkdf2 /dev/vdb -")
          machine.succeed("echo -n supersecret | cryptsetup open /dev/vdb secret -; mkfs.ext4 -q -L plain /dev/mapper/secret; cryptsetup close secret")
          out = run("systemd-cryptenroll --fido2-device=auto /dev/vdb", ("token PIN", "9999"), ("token PIN", "1234"), env="-E PASSWORD=supersecret")
          check(out, "Initializing FIDO2 credential on security token.", "PIN incorrect, please try again.", "Generating secret key on FIDO2 security token.", "New FIDO2 token enrolled as key slot 1.")
          machine.succeed("systemd-cryptenroll /dev/vdb | grep -E '^ *1 fido2'")

      with subtest("Unlock with the PIN, at the second attempt"):
          check(attach("fido2-device=auto", ("token PIN", "9999"), ("token PIN", "1234")), "Asking FIDO2 token for authentication.", "PIN of security token incorrect.")
          # Without the plugin of libcryptsetup.
          check(
              attach("fido2-device=auto", ("token PIN", "9999"), ("token PIN", "1234"), env="-E SYSTEMD_CRYPTSETUP_USE_TOKEN_MODULE=0"),
              "Security token requires PIN.", "PIN of security token incorrect.", "Unlocked volume via automatically discovered security FIDO2 token.",
          )

      with subtest("Nobody has to type anything"):
          run("systemd-cryptenroll --fido2-device=auto --fido2-with-client-pin=no --wipe-slot=fido2 /dev/vdb", env="-E PASSWORD=supersecret")
          machine.succeed("systemd-cryptenroll /dev/vdb | grep -c fido2 | grep -x 1")
          check(attach("fido2-device=auto,headless=yes"), "Please confirm presence on security token to unlock.")

      with subtest("What one systemd has enrolled the other one unlocks"):
          ours, upstream = "${package}", "${pkgs.systemd}"
          for enroll, unlock in [(upstream, ours), (ours, upstream)]:
              for with_pin, pin in [("yes", [("token PIN", "1234")]), ("no", [])]:
                  command = f"systemd-cryptenroll --fido2-device=auto --fido2-with-client-pin={with_pin} --wipe-slot=fido2 /dev/vdb"
                  check(run(f"{enroll}/bin/{command}", *pin, env="-E PASSWORD=supersecret"), "New FIDO2 token enrolled as key slot ")
                  attach("fido2-device=auto", *pin, programs=unlock)
                  out = attach("fido2-device=auto", *pin, programs=unlock, env="-E SYSTEMD_CRYPTSETUP_USE_TOKEN_MODULE=0")
                  check(out, "Unlocked volume via automatically discovered security FIDO2 token.")

      with subtest("The token is plugged in later"):
          machine.send_monitor_command("device_del token")
          machine.wait_until_succeeds("homectl --fido2-device=list 2>&1 | grep 'No FIDO2 devices found.'")
          machine.succeed("systemd-run --unit=late -E PATH -p RemainAfterExit=yes -p Type=oneshot --no-block systemd-cryptsetup attach secret /dev/vdb - fido2-device=auto")
          machine.wait_until_succeeds("journalctl -u late | grep 'Security token not present for unlocking volume .*, please plug it in.'")
          machine.send_monitor_command("device_add canokey,bus=usb-bus.0,file=canokey,id=token")
          machine.wait_until_succeeds("systemctl is-active late")
          machine.succeed("systemctl stop late; systemd-cryptsetup detach secret")

      with subtest("Enroll something else with the token instead of a password"):
          check(run("systemd-cryptenroll --unlock-fido2-device=auto --recovery-key /dev/vdb"), "Unlocked volume via automatically discovered security FIDO2 token.", "New recovery key enrolled as key slot 1.")
          token = machine.succeed("grep -l CanoKey /sys/class/hidraw/*/device/uevent | sed -E 's,.*/(hidraw[0-9]+)/.*,/dev/\\1,'").strip()
          for algorithm in ["es256", "eddsa"]:
              check(run(f"systemd-cryptenroll --unlock-fido2-device={token} --fido2-device={token} --fido2-credential-algorithm={algorithm} /dev/vdb", env="-p SetCredential=cryptenroll.fido2-pin:1234"), "New FIDO2 token enrolled as key slot ")
          machine.succeed("systemd-cryptenroll /dev/vdb >&2")

      with subtest("A home directory"):
          check(run("homectl create alice --storage=directory --fido2-device=auto --enforce-password-policy=no", ("token PIN", "1234"), env="-E NEWPASSWORD=wonderland-9"), "Generating secret key on FIDO2 security token.")
          check(machine.succeed("homectl inspect alice"), "FIDO2 Token: 1", "Password OK: yes")
          check(run("homectl activate alice", ("token PIN", "9999"), ("token PIN", "1234")), "Security token PIN incorrect, please try again.")
          assert "State: active" in machine.succeed("homectl inspect alice")
          machine.succeed("homectl deactivate alice")
          # Without the token there is the password. homed only looks for it when it has the PIN.
          machine.send_monitor_command("device_del token")
          machine.wait_until_succeeds("homectl --fido2-device=list 2>&1 | grep 'No FIDO2 devices found.'")
          check(run("homectl activate alice", ("token PIN", "1234"), ("password", "wonderland-9")), "Security token not inserted, please enter password.")
          machine.succeed("homectl deactivate alice")
          machine.send_monitor_command("device_add canokey,bus=usb-bus.0,file=canokey,id=token")
          machine.wait_until_succeeds("homectl --fido2-device=list | grep CanoKey")

      with subtest("Log in with the token"):
          # Messages of the kernel have moved the prompt away.
          machine.succeed("dmesg --console-off; systemctl restart getty@tty1")
          machine.wait_until_tty_matches("1", "login: ", timeout=30)
          machine.send_chars("alice\n")
          machine.wait_until_tty_matches("1", "Security token PIN:", timeout=30)
          machine.send_chars("1234\n")
          machine.wait_until_tty_matches("1", "alice@machine", timeout=30)
          machine.send_chars("exit\n")
          machine.wait_until_succeeds("homectl inspect alice | grep 'State: inactive'")
    '';
  }
