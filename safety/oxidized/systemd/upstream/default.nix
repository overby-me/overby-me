# Upstream's integration tests, unmodified, against upstream's systemd and
# against ours. See ../docs/TESTING.md.
{
  pkgs,
  # Our binaries, in bin/.
  oxidized-systemd,
}: let
  inherit (pkgs) lib;
  # TEST-90 and TEST-91 want a recent kernel.
  kernelPackages = pkgs.linuxPackages_latest;
  pristine = import ./systemd.nix {inherit pkgs kernelPackages;};

  # Debug information would dominate the size of the image.
  binaries = pkgs.runCommand "oxidized-systemd-stripped" {nativeBuildInputs = [pkgs.binutils];} ''
    mkdir -p $out/bin
    cp -L --no-preserve=mode ${oxidized-systemd}/bin/* $out/bin/
    find $out/bin -type f -print0 | xargs -0 -P $NIX_BUILD_CORES -n 4 strip --strip-debug
    chmod +x $out/bin/*
  '';

  # Only some of our programs, to tell their faults from each other's.
  pick = names:
    pkgs.runCommand "oxidized-systemd-parts" {} ''
      mkdir -p $out/bin
      ln -s ${lib.concatMapStringsSep " " (n: "${binaries}/bin/${n}") names} $out/bin/
    '';

  runner = overlay:
    import ./run.nix {
      inherit pkgs kernelPackages pristine;
      image = import ./image.nix {inherit pkgs kernelPackages pristine overlay;};
    };
in {
  inherit pristine;
  upstream = runner null;
  ours = runner binaries;
  # Upstream's systemd with the named programs of ours in it.
  mixed = names: runner (pick names);

  # Every test upstream registers. `registry` fails when this list is stale.
  tests = lib.filter (t: t != "") (lib.splitString "\n" (lib.readFile ./tests.txt));
  registry = pkgs.runCommand "systemd-test-registry" {nativeBuildInputs = [pkgs.jq];} ''
    jq -r '.[].name' ${pristine}/integration-tests.json | LC_ALL=C sort | diff ${./tests.txt} - && touch $out
  '';
}
