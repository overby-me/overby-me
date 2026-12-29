# Upstream systemd exactly as a distribution would install it: unpatched, with
# prefix /usr, and with its own tests. nixpkgs' package moves units, patches
# search paths and compiles store paths in, so upstream's test scripts cannot
# run against it unmodified.
{pkgs}: let
  inherit (pkgs) lib systemd;
in
  pkgs.stdenv.mkDerivation {
    pname = "systemd-pristine";
    inherit (systemd) version src;

    nativeBuildInputs =
      [
        (pkgs.python3.withPackages (ps: with ps; [jinja2 pefile pyelftools cryptography lxml packaging]))
        pkgs.jq
        pkgs.rsync
        # Which storage tests upstream registers depends on the devices it has.
        pkgs.qemu_kvm
      ]
      ++ systemd.nativeBuildInputs;
    buildInputs =
      systemd.buildInputs
      ++ (with pkgs; [
        glib
        dbus
        gnutls
        qrencode
        libxkbcommon
      ]);
    hardeningDisable = ["zerocallusedregs" "shadowstack"];

    postPatch = ''
      patchShebangs --build tools test/*.py test/*.sh src
    '';

    configurePhase = ''
      runHook preConfigure
      meson setup build ${lib.escapeShellArgs [
        "--prefix=/usr"
        "--sysconfdir=/etc"
        "--localstatedir=/var"
        "--libdir=lib"
        "--buildtype=debugoptimized"
        "-Dmode=release"
        "-Dversion-tag=${systemd.version}"
        "-Dtests=unsafe"
        "-Dinstall-tests=true"
        "-Dsplit-bin=false"
        "-Dman=disabled"
        "-Dhtml=disabled"
        "-Dselinux=disabled"
        "-Dapparmor=disabled"
        "-Dxenctrl=disabled"
        "-Dbpf-framework=enabled"
        "-Dvmlinux-h=provided"
        "-Dvmlinux-h-path=${pkgs.linuxPackages_latest.ebpf-headers}/vmlinux.h"
        "-Dukify=enabled"
        "-Dbootloader=enabled"
        "-Defi=true"
        "-Dsbat-distro=systemd-test"
        "-Dsbat-distro-summary=systemd test image"
        "-Dsbat-distro-url=https://systemd.io/"
        "-Dsbat-distro-pkgname=systemd"
        "-Dsbat-distro-version=${systemd.version}"
        "-Dsysupdate=enabled"
        "-Dsysupdated=enabled"
        # Release mode leaves it out unless asked. nixpkgs' systemd has it too.
        "-Dvmspawn=enabled"
        "-Dcreate-log-dirs=false"
        "-Dsshconfdir=/etc/ssh/ssh_config.d"
        "-Dsshdconfdir=/etc/ssh/sshd_config.d"
        "-Ddbuspolicydir=/usr/share/dbus-1/system.d"
        "-Ddbussessionservicedir=/usr/share/dbus-1/services"
        "-Ddbussystemservicedir=/usr/share/dbus-1/system-services"
        "-Ddbus-interfaces-dir=/usr/share/dbus-1/interfaces"
        "-Dpamconfdir=/usr/lib/pam.d"
        "-Dpamlibdir=/usr/lib/security"
      ]}
      runHook postConfigure
    '';

    buildPhase = "ninja -C build";
    installPhase = ''
      DESTDIR=$out meson install -C build --no-rebuild
      # How upstream would run each integration test, for ./run.nix.
      meson introspect build --tests |
        jq '[.[] | select(.suite | any(endswith("integration-tests"))) | {name, timeout, cmd: .cmd[1:]}]' \
          >$out/integration-tests.json
      # Undo what patchShebangs did for the build.
      find $out/usr -type f -perm -u+x -print0 | xargs -0 sed -i \
        -e '1s,^#!/nix/store/[^/]*/bin/python3,#!/usr/bin/env python3,' \
        -e '1s,^#!/nix/store/[^/]*/bin/\(bash\|sh\),#!/usr/bin/env \1,'
    '';

    # The image supplies interpreters at their usual paths.
    dontPatchShebangs = true;
    stripExclude = ["usr/lib/systemd/boot/efi/*" "usr/lib/systemd/tests/*"];
    dontStrip = true;
    # Symlinks such as environment.d/99-environment.conf lead into /etc.
    dontCheckForBrokenSymlinks = true;
  }
