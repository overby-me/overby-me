# A project module, applied to its own identity by the workspace.
#
# This one contributes what nixDir contributes - a devshell, NixOS
# configurations, checks - from the project's own directory rather than from a
# directory named after each output type. The file says which output it feeds
# and the project says what the entry is called, so `oxidized-nixos` appears
# nowhere below even though every name it produces starts with it.
{
  devShell = pkgs: {
    packages = with pkgs; [
      just
      nix-tree
    ];
  };

  nixosConfigurations = {
    default = _: {
      system = "x86_64-linux";
      modules = [
        ./base.nix
        ./systemd.nix
        ./bash.nix
        ./utilities.nix
        ./sudo.nix
        # ./coreutils.nix
      ];
    };

    # Absolute, so it keeps its own name: the stock NixOS this one is
    # measured against. A baseline is not a rung of the port.
    "/nixos-nix" = _: {
      system = "x86_64-linux";
      modules = [
        ./base.nix
      ];
    };
  };

  checks = {
    boot = pkgs: import ./nixos-test.nix {inherit pkgs;};
    # The same with our shell and utilities as well.
    utilities = pkgs: import ./utilities-test.nix {inherit pkgs;};
    # Everyday command lines of the utilities, with the originals and with ours.
    compare = pkgs: import ./compare {inherit pkgs;};
    # Single programs of oxidized-systemd under upstream's PID 1.
    rung1 = pkgs: import ./rung1-test.nix {inherit pkgs;};
    # All of it, in an entry of its own in the boot menu.
    rung2 = pkgs: import ./rung2-test.nix {inherit pkgs;};
  };
}
