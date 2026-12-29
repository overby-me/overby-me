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

  image = systemd: import ./image.nix {inherit pkgs kernelPackages pristine systemd;};

  fedora = import ./fedora {
    inherit pkgs pristine;
    inherit (image pristine) fixtures firmwareVariables;
  };
  # They want the policy or the packages of a distribution.
  fedoraTests = ["TEST-06-SELINUX" "TEST-88-UPGRADE"];

  runner = systemd: fedoraPackages: let
    run = image: import ./run.nix {inherit pkgs pristine image;};
    own = run (image systemd);
    onFedora = run (fedora.runnable (fedora.image fedoraPackages));
  in {
    inherit (own) boot;
    bootFedora = onFedora.boot;
    check = args:
      (
        if lib.elem args.name fedoraTests
        then onFedora
        else own
      )
      .check
      args;
  };
in {
  inherit pristine package fedora;
  upstream = runner pristine fedora.packages;
  ours = runner package fedora.ourPackages;

  # Every test upstream registers. `registry` fails when this list is stale.
  tests = lib.filter (t: t != "") (lib.splitString "\n" (lib.readFile ./tests.txt));
  registry = pkgs.runCommand "systemd-test-registry" {nativeBuildInputs = [pkgs.jq];} ''
    jq -r '.[].name' ${pristine}/integration-tests.json | LC_ALL=C sort | diff ${./tests.txt} - && touch $out
  '';
}
