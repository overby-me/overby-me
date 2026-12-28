({
  modulesPath,
  lib,
  ...
}: {
  imports = ["${modulesPath}/profiles/qemu-guest.nix"];

  system = {
    name = "oxidized-nixos";
    stateVersion = "25.11";
  };

  boot = {
    kernelParams = ["init=/nix/var/nix/profiles/system/init"];
    loader.grub.enable = false;
  };

  fileSystems."/" = {
    device = "/dev/disk/by-label/nixos";
    autoResize = true;
    fsType = "ext4";
  };

  # Enable systemd-networkd for network management (tests the Rust networkd)
  networking = {
    useNetworkd = true;
    useDHCP = false;
    # Let networkd handle DHCP per-interface via its .network files
  };

  systemd = {
    # Configure networkd to DHCP on all ethernet interfaces
    network = {
      enable = true;
      networks."10-ethernet" = {
        matchConfig.Name = "en* eth*";
        networkConfig = {
          DHCP = "ipv4";
          IPv6AcceptRA = true;
        };
        dhcpV4Config = {
          UseDNS = true;
          UseRoutes = true;
        };
      };
    };

    services = {
      # This VM does not use LVM and the lvm binary is not included in the
      # system closure, so the service fails at every boot.
      lvm-devices-import.enable = lib.mkForce false;
    };
  };

  services = {
    # Disable logrotate config validation at build time: the check runs
    # `logrotate --debug` which calls `id` to resolve user/group names,
    # but /etc/passwd doesn't exist inside the Nix build sandbox, causing:
    #   "id: cannot find name for user ID 0"
    logrotate.checkConfig = false;

    # Enable systemd-resolved for DNS resolution (tests the Rust resolved)
    resolved = {
      enable = true;
      settings.Resolve = {
        DNSSEC = "allow-downgrade";
        LLMNR = "true";
        FallbackDNS = ["1.1.1.1" "8.8.8.8"];
      };
    };

    getty.autologinUser = "nixos";
  };

  users.users = {
    nixos = {
      isNormalUser = true;
      extraGroups = ["wheel"];
      password = "nixos";
    };
  };
})
