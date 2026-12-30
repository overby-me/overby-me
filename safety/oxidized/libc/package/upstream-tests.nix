# The tests of others on the library, in a virtual machine: some set the clock or send signals to whatever they can reach.
{
  callPackage,
  lib,
  nushell,
  oxidized-libc ? callPackage ./. {},
  runCommand,
  runCommandCC,
  testers,
  # A regular expression for SUITE/NAME, to run only some.
  only ? "",
}: let
  sources = callPackage ./test-sources.nix {};
  programs =
    runCommandCC "oxidized-libc-upstream-tests" {
      nativeBuildInputs = [nushell];
      hardeningDisable = ["all"];
      passthru = {inherit sources;};
    } ''
      nu --no-config-file ${../tests/upstream/build.nu} ${oxidized-libc}/lib $out --support ${../tests/upstream/support.c} --only ${lib.escapeShellArg only} \
        ${lib.concatStringsSep " " (lib.mapAttrsToList (name: source: "--${name} ${source}") (lib.filterAttrs (_: lib.isDerivation) sources))}
    '';
  run = testers.nixosTest {
    name = "oxidized-libc-upstream-tests";
    nodes.machine = {
      environment.systemPackages = [nushell];
      # Nobody owns anything else than the directory it runs in.
      users.users = lib.genAttrs (map (n: "tester${toString n}") (lib.range 0 7)) (_: {
        isNormalUser = true;
        createHome = false;
      });
      documentation.enable = false;
      virtualisation.cores = 4;
      virtualisation.memorySize = 4096;
      virtualisation.diskSize = 4096;
    };
    globalTimeout = 3 * 60 * 60;
    testScript = ''
      machine.wait_for_unit("multi-user.target")
      machine.succeed("nu --no-config-file ${../tests/upstream/run.nu} ${programs} /tmp/results.nuon >&2", timeout=None)
      machine.copy_from_machine("/tmp/results.nuon")
    '';
  };
in
  runCommand "oxidized-libc-upstream-tests-judged" {
    nativeBuildInputs = [nushell];
    passthru = {inherit programs run;};
  } ''
    nu --no-config-file ${../tests/upstream/judge.nu} ${programs}/cases.nuon ${run}/results.nuon ${../tests/upstream/expected.nuon} | tee $out
  ''
