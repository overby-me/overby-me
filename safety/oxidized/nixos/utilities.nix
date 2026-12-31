# grep, sed, awk, tar, gzip and xz → ours, also in what NixOS and its packages run by its path. The initrd is packed before that and
# keeps the others.
{pkgs, ...}: let
  replacement = import ./replacement.nix {inherit pkgs;};
in {
  system.replaceDependencies.replacements =
    map ({
      original,
      ours,
    }: {
      oldDependency = original;
      newDependency = replacement original ours;
    }) [
      {
        original = pkgs.gnugrep;
        ours = pkgs.oxidized-grep;
      }
      {
        original = pkgs.gnused;
        ours = pkgs.oxidized-sed;
      }
      {
        original = pkgs.gawk;
        ours = pkgs.oxidized-awk;
      }
      {
        original = pkgs.gnutar;
        ours = pkgs.oxidized-tar;
      }
      {
        original = pkgs.gzip;
        ours = pkgs.oxidized-gzip;
      }
      {
        # Only its programs: the library stays, and ours uses it.
        original = pkgs.xz.bin;
        ours = pkgs.oxidized-xz;
      }
    ];
}
