{lib, ...}: let
  # The release of systemd that the programs are a port of. `pkgs.systemd` has to be the same: our package takes everything but the
  # programs from it, and the tests are its own. The `oxidized-systemd-upstream-pin` check fails when nixpkgs moves on. Compare the
  # C sources of both releases before you change this, see docs/ARCHITECTURE.md.
  expectedSystemdVersion = "262.2";

  readList = file: lib.filter (t: t != "") (lib.splitString "\n" (lib.readFile file));
in {
  devShell = pkgs: {
    packages = with pkgs; [
      just
      (rust-bin.stable.latest.default.override {
        extensions = ["rust-src"];
        targets = [
          "x86_64-unknown-linux-gnu"
          "x86_64-unknown-uefi"
        ];
      })
    ];
  };

  # For `systemd.package` of a NixOS configuration.
  packages.default = {callPackage, ...}: callPackage ./package/nixos.nix {};

  # libsystemd.so.0 and libudev.so.1, for the programs of others.
  packages.libs = import ./package/libraries.nix;

  checks = let
    upstream = pkgs: import ./upstream {inherit pkgs;};
    upstreamTests = readList ./upstream/tests.txt;

    nixos = pkgs:
      (import ./nixos {
        inherit pkgs;
        package = pkgs.oxidized-systemd;
      }).selection;

    # The two libraries, compared with upstream's and used by programs of nixpkgs.
    libraries = pkgs:
      import ./c-tests {
        inherit pkgs;
        package = pkgs.oxidized-systemd;
        libraries = pkgs.oxidized-systemd-libs;
      };

    check = name: value: {inherit name value;};
  in
    lib.listToAttrs (
      # Upstream's integration tests in a distribution-like image, with our programs and with upstream's.
      map (name: check "upstream-${name}" (pkgs: (upstream pkgs).ours.check {inherit name;})) upstreamTests
      ++ map (name: check "/c-systemd-upstream-${name}" (pkgs: (upstream pkgs).upstream.check {inherit name;})) upstreamTests
      # Tests of nixpkgs for its systemd, with ours. For the comparison there is `nixosTests` of nixpkgs.
      ++ map (name: check "nixos-${name}" (pkgs: (nixos pkgs).${name})) (readList ./nixos/tests.txt)
      # Tests of ours for what upstream's do not reach. With `package = pkgs.systemd` they run upstream's programs.
      ++ map (name:
        check name (pkgs:
          import (./nixos + "/${name}.nix") {
            inherit pkgs;
            package = pkgs.oxidized-systemd;
          })) [
        "apparmor"
        "bpf"
        "sleep"
        "graphics"
        "radios"
        "tokens"
        "pkcs11"
        "drivers"
        "terminal"
        "shutdown"
        "disks"
        "network"
        "pam"
        "machines"
        "desktop"
        "homes"
        "directory"
        "report"
        "images"
      ]
      # The same with drivers in a process of their own.
      ++ map (name:
        check "${name}-process" (pkgs:
          import (./nixos + "/${name}.nix") {
            inherit pkgs;
            package = pkgs.oxidized-systemd.override {drivers = "process";};
          })) ["pkcs11" "drivers"]
      ++ [
        (check "unit-tests" (pkgs:
          import ./unit-tests {
            inherit pkgs;
            package = pkgs.oxidized-systemd;
          }))
        # cryptsetup's own tests, with sd-luks in place of its library.
        (check "cryptsetup" (pkgs:
          import ./unit-tests/cryptsetup.nix {
            inherit pkgs;
            package = pkgs.oxidized-systemd;
          }))
        # The programs that work without a running system.
        (check "comparisons" (pkgs:
          import ./comparisons {
            inherit pkgs;
            inherit (upstream pkgs) pristine package;
          }))
        # systemd-boot and systemd-stub, which run on the firmware.
        (check "comparisons-boot" (pkgs:
          import ./comparisons/boot {
            inherit pkgs;
            inherit (upstream pkgs) pristine package;
          }))
        (check "c-libraries" (pkgs: (libraries pkgs).compare))
        (check "c-libraries-programs" (pkgs: (libraries pkgs).programs))
        (check "upstream-registry" (pkgs: (upstream pkgs).registry))
        (check "upstream-pin" (pkgs:
          pkgs.runCommand "oxidized-systemd-upstream-pin" {
            expected = expectedSystemdVersion;
            actual = pkgs.systemd.version;
          } ''
            if [ "$expected" != "$actual" ]; then
              echo "The port is one of systemd $expected, but nixpkgs has $actual: see expectedSystemdVersion in default.nix." >&2
              exit 1
            fi
            touch $out
          ''))
      ]
    );
}
