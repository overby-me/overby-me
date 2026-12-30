# TPMs that are reached through a driver in C, `libtss2-tcti-*.so`: credentials and the key of a disk, with one driver that has another inside, one
# that asks a service over D-Bus, and one that is a TPM itself. In which process they are depends on `$SYSTEMD_OPTION_DRIVERS`. With another systemd
# in `package` it shows that the test is right about what upstream does.
{
  pkgs,
  package,
}: let
  libraries = pkgs.lib.makeLibraryPath [pkgs.tpm2-tss pkgs.tpm2-abrmd];
in
  pkgs.testers.runNixOSTest {
    name = "oxidized-systemd-drivers";

    nodes.machine = {
      lib,
      pkgs,
      ...
    }: {
      systemd.package = lib.mkForce package;

      virtualisation.emptyDiskImages = [128];
      virtualisation.tpm.enable = true;
      security.tpm2 = {
        enable = true;
        abrmd.enable = true;
      };
      environment.systemPackages = with pkgs; [cryptsetup jq];
    };

    testScript = ''
      def run(device, command, env="", look=True):
          """Returns what the command prints, after a look at who has loaded the driver."""
          machine.succeed("journalctl --sync; journalctl --cursor-file=/tmp/cursor -n0")
          out = machine.succeed(f"env LD_LIBRARY_PATH=${libraries} SYSTEMD_LOG_LEVEL=debug SYSTEMD_LOG_TARGET=journal SYSTEMD_TPM2_DEVICE='{device}' TCTI_PCAP_FILE=/tmp/pcap {env} {command}")
          if not look:
              return out
          library = f"libtss2-tcti-{device.split(':')[0]}.so.0"
          machine.succeed("journalctl --sync")
          loaded = machine.succeed(f"journalctl --cursor-file=/tmp/cursor -o json --output-fields=MESSAGE,_COMM | jq -r 'select(.MESSAGE | tostring | contains(\"{library}\") and contains(\"dlopen\"))._COMM' | sort -u").split()
          program = "systemd-driver-host" if has_host else command[command.index("systemd-"):].split()[0]
          # A wrapper of nixpkgs has a dot before the name, and there is room for 15 characters.
          assert len(loaded) == 1 and program.startswith(loaded[0].lstrip(".")), f"{library} is loaded by {loaded}, not by {program}"
          return out


      machine.wait_for_unit("multi-user.target")
      has_host = machine.execute("test -e ${package}/lib/systemd/systemd-driver-host")[0] == 0
      machine.wait_for_unit("tpm2-abrmd.service")
      machine.succeed("echo -n supersecret | cryptsetup luksFormat -q --pbkdf-force-iterations=1000 --pbkdf=pbkdf2 /dev/vdb -")

      for device in ["pcap:device:/dev/tpmrm0", "tabrmd:", "libtpms:/var/lib/libtpms.state"]:
          with subtest(f"Credentials, {device}"):
              machine.succeed("echo -n 'a secret' >/tmp/secret")
              run(device, "systemd-creds encrypt --with-key=tpm2 --name=x /tmp/secret /tmp/encrypted")
              assert run(device, "systemd-creds decrypt --name=x /tmp/encrypted -") == "a secret"

          # That one forgets keys between two connections now and then, with upstream's programs as well.
          if device.startswith("libtpms:"):
              continue
          with subtest(f"A disk, {device}"):
              run(device, f"systemd-cryptenroll --wipe-slot=tpm2 --tpm2-device={device} /dev/vdb", env="PASSWORD=supersecret")
              for plugin in ["1", "0"]:
                  # The plugin of libcryptsetup does not say what it does.
                  run(device, f"systemd-cryptsetup attach secret /dev/vdb - tpm2-device={device},headless=yes", env=f"SYSTEMD_CRYPTSETUP_USE_TOKEN_MODULE={plugin}", look=plugin == "0")
                  machine.succeed("systemd-cryptsetup detach secret")

      with subtest("No such driver"):
          machine.fail("SYSTEMD_TPM2_DEVICE=nothing: systemd-creds encrypt --with-key=tpm2 --name=x /tmp/secret -")
    '';
  }
