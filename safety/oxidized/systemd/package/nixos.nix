# For `systemd.package` of a NixOS configuration: configured and laid out like the systemd of nixpkgs, which the modules expect.
{
  lib,
  callPackage,
  linuxPackages_latest,
  linux-pam,
  makeBinaryWrapper,
  pkgs,
  systemd,
  # What follows are options of ours. callPackage would fill in one that has the name of a package, such as `libc`.
  #
  # "rust" for crates in the place of OpenSSL, see ../docs/ARCHITECTURE.md. Not for a system that matters.
  crypto ? "library",
  # The same for sd-luks and sd-crypt in the place of libcryptsetup, and for our modules in the place of those of Linux-PAM. With sd-luks all
  # programs are under version 2 or later of the GPL.
  cryptsetupLibrary ? "library",
  pamModules ? "library",
  # "process" to load drivers in C, for security tokens and TPMs, in a process of their own. With a C library in Rust that is always so.
  drivers ? "library",
  # A C library in Rust for all programs that load nothing with these options, see ../docs/ARCHITECTURE.md. Not for a system that matters either.
  cLibrary ? null,
}: let
  upstream = systemd.override {
    # For the units and D-Bus files of nsresourced and mountfsd.
    vmlinux-btf = linuxPackages_latest.ebpf-headers;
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
    inherit cLibrary upstream;
    timeEpoch = mesonOptions.time-epoch;
    options =
      lib.listToAttrs (map (o:
        lib.nameValuePair (lib.toUpper (lib.replaceStrings ["-"] ["_"] o)) mesonOptions.${o})
      taken)
      // {
        PREFIX = out;
        APPARMOR = lib.boolToString (mesonOptions.apparmor or "" == "enabled");
        SELINUX = lib.boolToString (mesonOptions.selinux or "" == "enabled");
        # 0004-path-util.h-add-placeholder-for-DEFAULT_PATH_NORMAL.patch
        DEFAULT_PATH = "${out}/bin/";
        # 0002-Change-usr-share-zoneinfo-to-etc-zoneinfo.patch
        ZONEINFO_DIR = "/etc/zoneinfo";
        # 0001-Don-t-try-to-unmount-nix-or-nix-store.patch
        OS_MOUNTS = "/nix:/nix/store";
        # 0005-core-don-t-taint-on-unmerged-usr.patch
        TAINT_UNMERGED_USR = "false";
        # What libpam has compiled in.
        PAM_MODULE_DIR = "${linux-pam}/lib/security";
        PAM_VENDORDIR = "${linux-pam}/etc";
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
      }
      // lib.filterAttrs (_: v: v != "library") {
        CRYPTO = crypto;
        CRYPTSETUP = cryptsetupLibrary;
        DRIVERS = drivers;
        PAM_MODULES = pamModules;
      };
  })
  .overrideAttrs (finalAttrs: old: {
    nativeBuildInputs = old.nativeBuildInputs ++ [makeBinaryWrapper];

    postFixup =
      old.postFixup
      + ''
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
        inherit cLibrary upstream;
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

    meta =
      lib.optionalAttrs (cryptsetupLibrary == "rust") {
        longDescription = ''
          This build has crates/sd-luks in it, a translation of libcryptsetup under version 2 or later of the GPL. So libsystemd-shared and all
          programs are under that license as a whole. The others are those of libsystemd.so.0, libudev.so.1, the modules for PAM and libc, and files.
        '';
      }
      // {
        description = "systemd, rewritten in Rust";
        homepage = "https://tangled.org/overby.me/overby.me/tree/main/safety/oxidized/systemd";
        # See ../LICENSES/README.md.
        license = with lib.licenses; [lgpl21Plus gpl2Plus bsd2 bsd3 cc0 mit mit0 ofl];
        maintainers = with lib.maintainers; [overby-me];
        mainProgram = "systemctl";
        platforms = ["x86_64-linux"];
        outputsToInstall = ["out" "man"];
        # As in nixpkgs: other packages may have better programs of the same name.
        priority = 10;
      };
  })
