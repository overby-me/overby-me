# For `systemd.package` of a NixOS configuration: configured and laid out like the systemd of nixpkgs, which the modules expect.
{
  lib,
  callPackage,
  linuxPackages_latest,
  makeBinaryWrapper,
  pkgs,
  systemd,
  systemdLibs,
}: let
  upstream = systemd.override {
    # For the units and D-Bus files of nsresourced and mountfsd.
    vmlinux-btf = linuxPackages_latest.ebpf-headers;
    # Upstream only builds it in developer mode, and we have none.
    withVmspawn = false;
  };

  # The options of nixpkgs that programs have compiled in. The rest decides about files.
  mesonOptions = lib.listToAttrs (
    lib.filter (o: o != null) (
      map (
        flag: let
          m = lib.match "-D([a-z0-9-]+)=(.*)" flag;
        in
          if m == null
          then null
          else lib.nameValuePair (lib.elemAt m 0) (lib.elemAt m 1)
      )
      upstream.mesonFlags
    )
  );
  taken = [
    "default-user-shell"
    "kexec-path"
    "loadkeys-path"
    "mount-path"
    "nologin-path"
    "ntp-servers"
    "setfont-path"
    "sulogin-path"
    "swapoff-path"
    "swapon-path"
    "tty-gid"
    "umount-path"
  ];
  out = placeholder "out";
in
  (callPackage ./. {
    inherit upstream;
    timeEpoch = mesonOptions.time-epoch;
    options =
      lib.listToAttrs (map (o:
        lib.nameValuePair (lib.toUpper (lib.replaceStrings ["-"] ["_"] o)) mesonOptions.${o})
      taken)
      // {
        PREFIX = out;
        # 0004-path-util.h-add-placeholder-for-DEFAULT_PATH_NORMAL.patch
        DEFAULT_PATH = "${out}/bin/";
        # 0002-Change-usr-share-zoneinfo-to-etc-zoneinfo.patch
        ZONEINFO_DIR = "/etc/zoneinfo";
        # 0001-Don-t-try-to-unmount-nix-or-nix-store.patch
        OS_MOUNTS = "/nix:/nix/store";
        # 0005-core-don-t-taint-on-unmerged-usr.patch
        TAINT_UNMERGED_USR = "false";
        # From the compiler flags of the package.
        SYSTEMD_BINARY_PATH = "/run/current-system/systemd/lib/systemd/systemd";
        SYSTEM_SHUTDOWN_PATH = "/etc/systemd/system-shutdown";
        SYSTEM_SLEEP_PATH = "/etc/systemd/system-sleep";
        # Upstream's programs use libkmod, which nixpkgs patches to look here.
        MODULES_DIRS = lib.concatStringsSep ":" [
          "/run/booted-system/kernel-modules/lib/modules"
          "/run/current-system/kernel-modules/lib/modules"
          "/lib/modules"
        ];
      };
  })
  .overrideAttrs (finalAttrs: old: {
    nativeBuildInputs = old.nativeBuildInputs ++ [makeBinaryWrapper];

    # nixpkgs leaves it out. Without it localed accepts keyboard layouts unchecked, and logs that it could not check them.
    autoPatchelfIgnoreMissingDeps = ["libxkbcommon.so.0"];

    postFixup =
      old.postFixup
      + ''
        # What other packages are linked to anyway, so that nothing of upstream's own package stays.
        for link in ${systemdLibs}/lib/lib{systemd,udev}.so*; do ln -sfn $link $out/lib/; done
        # Like the systemd of nixpkgs, whose libcryptsetup looks for the plugins in the library path.
        for program in systemd-cryptsetup systemd-cryptenroll; do
          wrapProgram $out/bin/$program --prefix LD_LIBRARY_PATH : $out/lib/cryptsetup
        done
      '';

    # As in the package of nixpkgs, but with our program.
    doInstallCheck = true;
    installCheckPhase = ''
      runHook preInstallCheck
      $out/bin/udevadm verify --resolve-names=late --no-style $out/lib/udev/rules.d
      runHook postInstallCheck
    '';

    passthru =
      (old.passthru or {})
      // {
        inherit upstream;
        inherit (upstream) interfaceVersion kbd kmod util-linux;
        # As the systemd of nixpkgs has them.
        nixosTests =
          (import ../nixos {
            inherit pkgs;
            package = finalAttrs.finalPackage;
          }).all;
      }
      # What is there is what upstream's build has, see install.nu.
      // lib.filterAttrs (name: _: lib.hasPrefix "with" name) upstream.passthru;

    meta = {
      description = "systemd, rewritten in Rust";
      homepage = "https://tangled.org/overby.me/overby.me/tree/main/safety/oxidized/systemd";
      license = lib.licenses.mit;
      maintainers = with lib.maintainers; [overby-me];
      mainProgram = "systemctl";
      platforms = ["x86_64-linux"];
      outputsToInstall = ["out" "man"];
      # As in nixpkgs: other packages may have better programs of the same name.
      priority = 10;
    };
  })
