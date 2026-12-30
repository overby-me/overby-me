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
    # As in ./systemd.nix, which has no `mesonFlags` to read them from. Without them there is no .sbat, which the stub measures.
    bootOptions = {
      SBAT_DISTRO = "systemd-test";
      SBAT_DISTRO_SUMMARY = "systemd test image";
      SBAT_DISTRO_URL = "https://systemd.io/";
    };
  };

  image = systemd: import ./image.nix {inherit pkgs kernelPackages pristine systemd;};

  fedora = import ./fedora {
    inherit pkgs pristine;
    inherit (image pristine) fixtures firmwareVariables;
  };
  # They want the policy or the packages of a distribution.
  fedoraTests = ["TEST-06-SELINUX" "TEST-88-UPGRADE"];

  # Tests that want a library of ours to need one that is written in C, see ../docs/TEST-OVERRIDES.md#tests-that-are-changed. `upstream`
  # runs them as they are.
  changed.TEST-65-ANALYZE = pkgs.runCommand "TEST-65-ANALYZE-without-libmount" {} ''
    units=usr/lib/systemd/tests/testdata/units
    mkdir -p $out/$units
    cp ${pristine}/$units/TEST-65-ANALYZE.sh $out/$units/
    chmod u+w $out/$units/TEST-65-ANALYZE.sh
    substituteInPlace $out/$units/TEST-65-ANALYZE.sh --replace-fail \
      "index(\"libmount.so.1\") != null))')\" 'true'" "index(\"libmount.so.1\") != null))')\" 'false'"
  '';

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
  ours = let
    tests = runner package fedora.ourPackages;
  in
    tests
    // {
      check = args:
        tests.check (lib.optionalAttrs (changed ? ${args.name}) {
            patch = changed.${args.name};
            checkName = "${args.name}-changed";
          }
          // args);
    };

  # Every test upstream registers. `registry` fails when this list is stale.
  tests = lib.filter (t: t != "") (lib.splitString "\n" (lib.readFile ./tests.txt));
  registry = pkgs.runCommand "systemd-test-registry" {nativeBuildInputs = [pkgs.jq];} ''
    jq -r '.[].name' ${pristine}/integration-tests.json | LC_ALL=C sort | diff ${./tests.txt} - && touch $out
  '';
}
