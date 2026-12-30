# cryptsetup's own tests with crates/sd-luks and crates/sd-crypt in place of libcryptsetup, and with libcryptsetup, in a virtual machine. See
# ../docs/TESTING.md and the table in ../docs/TEST-OVERRIDES.md.
{
  pkgs,
  package,
  # The C interface of sd-luks that is only there for this.
  library ?
    pkgs.stdenv.mkDerivation {
      pname = "oxidized-systemd-libcryptsetup-for-tests";
      inherit (package) version src cargoDeps;
      nativeBuildInputs = with pkgs; [cargo rustPlatform.cargoSetupHook rustc];
      buildPhase = "cargo build --release --frozen -p sd-luks --example libcryptsetup -j $NIX_BUILD_CORES";
      installPhase = "install -D target/release/examples/libcryptsetup $out/libcryptsetup.so.12";
    },
  # A few of them, or all that cryptsetup.nuon has
  only ? [],
}: let
  tests = pkgs.stdenv.mkDerivation {
    pname = "cryptsetup-tests";
    inherit (pkgs.cryptsetup) version src;
    buildInputs = with pkgs; [cryptsetup lvm2 popt];
    dontConfigure = true;
    # As its own build has it
    env.NIX_CFLAGS_COMPILE = "-DUSE_LUKS2_REENCRYPTION=1";
    buildPhase = ''
      touch config.h
      patchShebangs tests
      make -C tests -f Makefile.localtest check-programs
      # The same programs, but one of their cases at a time: whoever fails ends the program, and none behind it would run.
      substituteInPlace tests/api_test.h --replace-fail '#define RUN_(x, y)	do { reset_log();' \
        '#define RUN_(x, y)	do { if (getenv("CASE") && strcmp(getenv("CASE"), #x)) break; reset_log();'
      rm tests/api-test{,-2}{,.o}
      make -C tests -f Makefile.localtest api-test api-test-2
      rm tests/*.o
    '';
    installPhase = "cp -r tests $out";
    dontFixup = true;
  };
in
  pkgs.testers.runNixOSTest {
    name = "oxidized-systemd-cryptsetup-tests";

    nodes.machine = {
      boot.kernelPackages = pkgs.linuxPackages_latest;
      virtualisation = {
        cores = 4;
        memorySize = 3072;
        diskSize = 8192;
      };
      environment.systemPackages = with pkgs; [
        cryptsetup
        e2fsprogs
        expect
        jq
        keyutils
        lvm2
        nushell
        openssl
        strace
        swtpm
        tpm2-tools
        util-linux
        which
        xfsprogs
        xxd
        xz
      ];
      systemd.tmpfiles.rules = ["L /bin/bash - - - - ${pkgs.bash}/bin/bash"];
    };

    testScript = ''
      machine.wait_for_unit("multi-user.target")
      status, _ = machine.execute(
          "nu --no-config-file ${./cryptsetup.nu} ${./cryptsetup.nuon} ${tests} ${pkgs.lib.getBin pkgs.cryptsetup}/bin ${library} /tmp/logs ${toString only} >&2",
          timeout=10800,
      )
      machine.copy_from_machine("/tmp/logs")
      assert status == 0, "not as expected, see logs/"
    '';

    passthru = {inherit library tests;};
  }
