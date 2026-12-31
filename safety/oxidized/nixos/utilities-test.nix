# The machine of nixos-test.nix with bash.nix and utilities.nix: all that NixOS runs there in shell scripts runs with ours.
#
# With both `false` nothing is replaced. That shows whether the script asks for something that the originals do not do either.
#
# Run with: nix build .#checks.x86_64-linux.oxidized-nixos-utilities
{
  pkgs,
  bash ? true,
  utilities ? true,
}: let
  inherit (pkgs) lib;
  path = package: builtins.unsafeDiscardStringContext "${package}";
  bashes = map path [pkgs.bashNonInteractive];
  others = map path (with pkgs; [gnugrep gnused gawk gnutar gzip xz.bin]);
  replaced = lib.optionals bash bashes ++ lib.optionals utilities others;
  programs = lib.optionals utilities ["grep" "sed" "awk" "tar" "gzip" "xz"];
in
  import ./nixos-test.nix {
    inherit pkgs;
    name = "oxidized-nixos-utilities";
    modules =
      [
        {
          # Runs gzip by its path.
          services.logrotate = {
            enable = true;
            checkConfig = false;
            settings."/var/log/rotated.log" = {
              compress = true;
              postrotate = "echo rotated > /tmp/rotated";
            };
          };
        }
      ]
      ++ lib.optional bash ./bash.nix
      ++ lib.optional utilities ./utilities.nix;
    script = ''
      with subtest("Nothing in the system refers to an original"):
          closure = machine.succeed("nix-store --query --requisites /run/current-system").split()
          left = [path for path in closure if path in ${builtins.toJSON replaced}]
          assert left == [], left
          for name in ${builtins.toJSON programs}:
              machine.succeed(f"readlink -f $(type -P {name}) | grep oxidized-")
          ${lib.optionalString bash "machine.succeed(\"readlink -f $(sed -n '1s/^#! *//p' $(type -P nixos-version)) | grep oxidized-bash\")"}

      with subtest("Archives"):
          for option, suffix in [("", ""), ("-z", ".gz"), ("-J", ".xz")]:
              machine.succeed(f"tar -C /etc -c -h {option} -f /tmp/etc.tar{suffix} --exclude=.updated systemd pam.d profile")
              machine.succeed(f"mkdir /tmp/etc{suffix}x && tar -C /tmp/etc{suffix}x -xf /tmp/etc.tar{suffix}")
              machine.succeed(f"diff -r -x .updated $(readlink -f /etc/systemd) /tmp/etc{suffix}x/systemd")
              machine.succeed(f"cmp /etc/profile /tmp/etc{suffix}x/profile")

      with subtest("Archives with owners and devices, as root"):
          print(machine.succeed("${pkgs.nushell}/bin/nu --no-config-file ${../tar/compare.nu} ${pkgs.gnutar}/bin/tar $(type -P tar)"))

      with subtest("Scripts that come with gzip and xz"):
          machine.succeed("cp -L /etc/passwd /tmp/users && gzip -k /tmp/users && xz -k /tmp/users")
          for command in ["zgrep", "xzgrep"]:
              suffix = "gz" if command == "zgrep" else "xz"
              assert machine.succeed(f"{command} -c '^alice:' /tmp/users.{suffix}") == "1\n"
              machine.fail(f"{command} '^nobody-of-that-name:' /tmp/users.{suffix}")
          machine.succeed("zcmp /tmp/users.gz /tmp/users")

      with subtest("Text"):
          assert machine.succeed("awk -F: '$1 == \"alice\" {print $6}' /etc/passwd") == "/home/alice\n"
          machine.succeed("sed -i -E 's/^(alice):[^:]*/\\1:y/; /^root:/d' /tmp/users")
          machine.succeed("grep -q '^alice:y:' /tmp/users")
          machine.fail("grep '^root:' /tmp/users")
          assert machine.succeed("grep -rlE '^PRETTY_NAME=' /etc/os-release") == "/etc/os-release\n"

      with subtest("Tools of NixOS that are scripts"):
          machine.succeed("nixos-version")
          machine.succeed("echo text > /var/log/rotated.log")
          machine.succeed("logrotate=$(systemctl cat logrotate.service | sed -n 's/^ExecStart=//p'); $logrotate --force")
          assert machine.succeed("zcat /var/log/rotated.log.1.gz; cat /tmp/rotated") == "text\nrotated\n"
          machine.succeed("nixos-rebuild --help >/dev/null || nixos-rebuild-ng --help >/dev/null")

      with subtest("No script has complained"):
          complaints = machine.succeed(
              "journalctl -b -o short-monotonic --no-hostname"
              " | grep -v ' kernel: ' | grep -iE 'syntax error|command not found|unbound variable|bad substitution|(un|not )supported|not implemented|panicked|(invalid|unknown|unrecognized) option'"
              " || true"
          )
          assert complaints == "", complaints
    '';
  }
