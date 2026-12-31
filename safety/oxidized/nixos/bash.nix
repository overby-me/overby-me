# The bash that runs scripts → oxidized-bash, also where NixOS and its packages name it by its path. The initrd is packed before
# that and keeps bash.
#
# `bashInteractive`, the shell of people who log in, stays: ours reads neither /etc/profile nor ~/.bashrc, and has no line editing.
{pkgs, ...}: let
  replacement = import ./replacement.nix {inherit pkgs;};
in {
  system.replaceDependencies.replacements = [
    {
      oldDependency = pkgs.bashNonInteractive;
      newDependency = replacement pkgs.bashNonInteractive pkgs.oxidized-bash;
    }
  ];
}
