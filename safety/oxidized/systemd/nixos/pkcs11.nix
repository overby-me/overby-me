# A token for PKCS#11 that asks for a PIN, which SoftHSM has in files: enrolled for a disk, asked for when that is unlocked, and as the key to a
# home directory. Once with the module in the process, and once with `remote:`, where it runs in p11-kit's. With another systemd in `package` it
# shows that the test is right about what upstream does.
{
  pkgs,
  package,
}: let
  module = "${pkgs.softhsm}/lib/softhsm/libsofthsm2.so";
  configuration = pkgs.writeText "softhsm2.conf" ''
    directories.tokendir = /var/lib/softhsm
    objectstore.backend = file
  '';
in
  pkgs.testers.runNixOSTest {
    name = "oxidized-systemd-pkcs11";

    nodes.machine = {
      lib,
      pkgs,
      ...
    }: {
      systemd.package = lib.mkForce package;

      virtualisation.emptyDiskImages = [128];
      services.homed.enable = true;
      services.userdbd.silenceHighSystemUsers = true;
      # homework has the module in its process.
      systemd.services.systemd-homed.environment.SOFTHSM2_CONF = "${configuration}";
      environment.variables.SOFTHSM2_CONF = "${configuration}";
      environment.etc."pkcs11/modules/softhsm.module".source = "/run/softhsm.module";
      environment.systemPackages = with pkgs; [
        cryptsetup
        jq
        opensc
        openssl
        softhsm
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
          machine.succeed(f"systemd-run --unit=run --no-block -p Type=oneshot -p RemainAfterExit=yes -E SYSTEMD_LOG_LEVEL=info -E SOFTHSM2_CONF -E PATH {env} {command}")
          for question, reply in answers:
              machine.succeed(f"answer '{question}' '{reply}'")
          machine.wait_until_succeeds("test $(systemctl show -P SubState run) != start")
          out = machine.succeed("journalctl --sync; journalctl -o cat _SYSTEMD_INVOCATION_ID=$(systemctl show -P InvocationID run)")
          assert machine.succeed("systemctl show -P SubState run").strip() == result, out
          machine.succeed("systemctl stop run; systemctl reset-failed run 2>/dev/null || true")
          return out


      def check(text, *needles):
          for needle in needles:
              assert needle in text, f"{text}\nhas no '{needle}'"


      def configure(settings):
          machine.succeed(f"echo '{settings}' >/run/softhsm.module")


      TOKEN = "pkcs11-tool --module ${module} --token-label Token --pin 1234"
      WRONG = ("Please enter PIN for security token", "9999")
      RIGHT = ("PIN has been entered incorrectly previously, please enter correct PIN", "1234")

      machine.wait_for_unit("multi-user.target")

      with subtest("A token with two keys"):
          machine.succeed("mkdir -p /var/lib/softhsm; softhsm2-util --init-token --free --label Token --pin 1234 --so-pin 12345678")
          for name, kind, usage in [("rsa", "RSA:2048", "decrypt"), ("ec", "EC:prime256v1", "derive")]:
              machine.succeed(f"{TOKEN} --keypairgen --key-type {kind} --label {name} --usage-{usage}")
          machine.succeed("echo -n supersecret | cryptsetup luksFormat -q --pbkdf-force-iterations=1000 --pbkdf=pbkdf2 /dev/vdb -")

      for settings in ["module: ${module}", "remote: |${pkgs.p11-kit.bin}/bin/p11-kit remote ${module}"]:
          configure(settings)
          for key, how in [("rsa", "Successfully decrypted key with security token"), ("ec", "Successfully derived key with security token")]:
              with subtest(f"A disk, {key}, {settings}"):
                  uri = f"pkcs11:token=Token;object={key}"
                  out = run(f"systemd-cryptenroll --wipe-slot=pkcs11 --pkcs11-token-uri='{uri}' /dev/vdb", WRONG, RIGHT, env="-E PASSWORD=supersecret")
                  check(out, "PIN for token 'Token' is incorrect, please try again.", "Successfully logged into security token 'Token'.", "New PKCS#11 token enrolled as key slot ")
                  # With the plugin of libcryptsetup, which asks in its own words, and without
                  for plugin, answers in [("1", [("LUKS2 token PIN", "9999"), ("LUKS2 token PIN", "1234")]), ("0", [WRONG, RIGHT])]:
                      env = f"-E SYSTEMD_CRYPTSETUP_USE_TOKEN_MODULE={plugin}"
                      check(run("systemd-cryptsetup attach secret /dev/vdb - pkcs11-uri=auto", *answers, env=env), how)
                      machine.succeed("systemd-cryptsetup detach secret")
                  # Nobody is asked.
                  check(run("systemd-cryptsetup attach secret /dev/vdb - pkcs11-uri=auto,headless=yes", env="-E PIN=1234"), how)
                  machine.succeed("systemd-cryptsetup detach secret")

              with subtest(f"A home directory, {key}, {settings}"):
                  out = run(f"homectl create alice --storage=directory --pkcs11-token-uri='{uri}' --enforce-password-policy=no", WRONG, RIGHT, env="-E NEWPASSWORD=wonderland-9")
                  check(out, "Successfully logged into security token 'Token'.")
                  check(machine.succeed("homectl inspect alice"), f"PKCS11 Token: {uri}", "Password OK: yes")
                  check(run("homectl activate alice", ("token PIN", "9999"), ("token PIN", "1234")), "Security token PIN incorrect, please try again")
                  assert "State: active" in machine.succeed("homectl inspect alice")
                  machine.succeed("homectl deactivate alice")
                  # Without the token there is the password.
                  configure("x: y")
                  check(run("homectl activate alice", ("enter password", "wonderland-9")), "Security token not inserted, please enter password.")
                  configure(settings)
                  machine.succeed("homectl deactivate alice; homectl remove alice")

      with subtest("Who has the module"):
          configure("module: ${module}")
          # It ends at the empty slot that SoftHSM always has.
          run("systemd-cryptenroll --pkcs11-token-uri=list", env="-E SYSTEMD_LOG_LEVEL=debug -E SYSTEMD_LOG_TARGET=journal", result="failed")
          loaded = machine.succeed("journalctl -b -o json --output-fields=MESSAGE,_COMM | jq -r 'select(.MESSAGE | tostring | startswith(\"opened module: \"))._COMM' | sort -u").split()
          has_host = machine.execute("test -e ${package}/lib/systemd/systemd-driver-host")[0] == 0
          # Upstream's says nothing.
          assert loaded == ["systemd-driver-"] if has_host else "systemd-driver-" not in loaded, loaded

      with subtest("Too many wrong PINs"):
          out = run("systemd-cryptsetup attach secret /dev/vdb - pkcs11-uri=auto,tries=1", WRONG, (RIGHT[0], "9999"), (RIGHT[0], "9999"), env="-E SYSTEMD_CRYPTSETUP_USE_TOKEN_MODULE=0", result="failed")
          check(out, "Too many attempts to log into token 'Token'.")
    '';
  }
