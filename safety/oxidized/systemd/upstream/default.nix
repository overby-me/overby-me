# Upstream's integration tests, unmodified, against upstream's systemd and
# against ours. See ../docs/TESTING.md.
{pkgs}: let
  inherit (pkgs) lib;
  kernelPackages = import ./kernel.nix {inherit pkgs;};
  pristine = import ./systemd.nix {inherit pkgs;};

  # Upstream's tree with our programs in it, and with upstream's behaviour:
  # none of the options that NixOS needs.
  package = pkgs.callPackage ../package {
    upstream = pristine;
    prefixInOutput = "/usr";
    complete = true;
  };

  runner = systemd:
    import ./run.nix {
      inherit pkgs pristine;
      image = import ./image.nix {inherit pkgs kernelPackages pristine systemd;};
    };
in {
  inherit pristine package;
  upstream = runner pristine;
  ours = runner package;

  # Every test upstream registers. `registry` fails when this list is stale.
  tests = lib.filter (t: t != "") (lib.splitString "\n" (lib.readFile ./tests.txt));
  registry = pkgs.runCommand "systemd-test-registry" {nativeBuildInputs = [pkgs.jq];} ''
    jq -r '.[].name' ${pristine}/integration-tests.json | LC_ALL=C sort | diff ${./tests.txt} - && touch $out
  '';
}
