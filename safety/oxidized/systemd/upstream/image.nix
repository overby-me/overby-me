# The disk image upstream's integration tests boot, assembled from Nix packages
# instead of by mkosi. Follows mkosi/mkosi.conf in the systemd source: a merged
# /usr, upstream's units, presets and sysusers, and the same partition layout.
{
  pkgs,
  kernelPackages,
  # Upstream systemd, from ./systemd.nix.
  pristine,
  # The one in the image, in the same layout.
  systemd,
}: let
  inherit (kernelPackages) kernel;
  tree = import ./tree.nix {inherit pkgs systemd;};
  fixtures = import ./fixtures.nix {inherit pkgs pristine;};
  initrd = import ./initrd.nix {inherit pkgs pristine systemd tree kernel;};
  esp = import ./esp.nix {
    inherit pkgs pristine tree fixtures kernel initrd;
    uki = systemd;
  };
  src = "${pristine.src}/mkosi";

  programs = import ./programs.nix {inherit pkgs;};

  # nixpkgs points the broker at NixOS paths. Some tests boot a container that
  # has nothing but this image's /usr, which does not get far without a bus.
  dbus-broker = pkgs.dbus-broker.overrideAttrs (old: {
    patches = builtins.filter (p: baseNameOf (toString p) != "paths.patch") old.patches;
    postPatch =
      (old.postPatch or "")
      + ''
        substituteInPlace src/launch/launcher.c --replace-fail 'BINDIR "/dbus-broker"' '"/usr/bin/dbus-broker"'
      '';
  });

  # TEST-87-AUX-UTILS-VM asks it whether libdw is recent enough.
  pkgconf = pkgs.pkgconf-unwrapped.overrideAttrs (old: {
    mesonFlags = (old.mesonFlags or []) ++ ["-Dwith-pkg-config-dir=/usr/lib/pkgconfig"];
  });

  # For the guests that TEST-87-AUX-UTILS-VM boots with systemd-vmspawn. Without display and sound, as in the package that
  # distributions have for that, or else the libraries of a desktop would come along.
  qemu = pkgs.qemu.override {
    hostCpuOnly = true;
    enableDocs = false;
    alsaSupport = false;
    brlttySupport = false;
    gtkSupport = false;
    jackSupport = false;
    libiscsiSupport = false;
    ncursesSupport = false;
    pipewireSupport = false;
    pulseSupport = false;
    sdlSupport = false;
    smartcardSupport = false;
    spiceSupport = false;
    vncSupport = false;
  };

  python = pkgs.python3.withPackages (ps: with ps; [cryptography packaging pefile pexpect psutil pytest]);

  locales = pkgs.glibcLocales.override {
    allLocales = false;
    locales = ["C.UTF-8/UTF-8" "en_US.UTF-8/UTF-8" "de_DE.UTF-8/UTF-8"];
  };

  # mkosi.conf and mkosi.conf.d/arch/mkosi.conf, by nixpkgs name.
  tools = tree.runtimeOutputs (with pkgs; [
    tree.bash
    acl
    attr
    bind.dnsutils
    binutils
    bpftools
    btrfs-progs
    coreutils
    cpio
    tree.cryptsetup
    curl
    programs.dfuzzer
    programs.dhcp
    dbus
    dbus-broker
    diffutils
    dnsmasq
    dosfstools
    e2fsprogs
    elfutils
    erofs-utils
    evemu
    file
    findutils
    gawk
    getent
    glibc
    gnugrep
    gnupg
    gnused
    gnutar
    gnutls
    gzip
    hostname
    iproute2
    iputils
    jq
    kbd
    keyutils
    kmod
    knot-dns
    less
    libcap
    linux-pam
    lsof
    lvm2
    mdadm
    mtools
    multipath-tools
    ncurses
    nftables
    nmap
    nvme-cli
    openiscsi
    opensc
    openssh
    openssl
    p11-kit
    pciutils
    pkgconf
    polkit
    procps
    psmisc
    python
    qemu
    qrencode
    quota
    radvd
    rsync
    sbsigntool
    shadow
    socat
    softhsm
    squashfsTools
    strace
    stress-ng
    tree.swtpm
    tgt
    tpm2-tools
    pkgs.tree # not ours
    util-linux
    virtiofsd
    which
    wireguard-tools
    xfsprogs
    xz
    zsh
    zstd
  ]);
in
  pkgs.runCommand "systemd-test-image.qcow2" {
    nativeBuildInputs = with pkgs; [e2fsprogs dosfstools mtools fakeroot patchelf qemu-utils util-linux];
    __structuredAttrs = true;
    unsafeDiscardReferences.out = true;
    # For ./run.nix.
    passthru = {
      inherit fixtures initrd;
      inherit (esp) buildUki;
      firmwareVariables = "${esp}/OVMF_VARS.fd";
      kernel = "${kernel}/bzImage";
      root = "5f1a6ea1-4ba8-4c1b-9b4d-0f5b6e0b0a11";
      needsInitrd = false;
    };
  } ''
    cat >build.sh <<'BUILD'
    set -eu
    shopt -s nullglob
    root=$1
    ${tree.base}
    mkdir -p $root/{boot,efi} $root/usr/local/{bin,sbin,lib,share} $root/etc/dbus-1/system.d
    cp -r --no-preserve=ownership,mode ${./files}/. $root/
    ${tree.install tools (tools ++ [systemd])}
    ${tree.relocate}
    ${tree.store (tools ++ [systemd])}
    # A wrapper that finds its modules by its own path.
    ln -sfn ${python}/bin/python3 $root/usr/bin/python3

    for name in unix_chkpwd su passwd pkexec newuidmap newgidmap; do
      chmod 4755 $root/usr/bin/$name
    done
    # Nix's glibc keeps the cache in its store path.
    rm -f $root/usr/bin/ldconfig
    printf '#!/bin/sh\nexec ${pkgs.glibc.bin}/bin/ldconfig -C /etc/ld.so.cache -f /etc/ld.so.conf "$@"\n' >$root/usr/bin/ldconfig
    chmod 0755 $root/usr/bin/ldconfig

    cp -r --no-preserve=mode,ownership ${kernel.modules or kernel}/lib/modules $root/usr/lib/modules
    cp ${kernel}/bzImage $root/usr/lib/modules/${kernel.modDirVersion}/vmlinuz
    rm -rf $root/usr/share/{keymaps,consolefonts}
    cp -rL --no-preserve=mode ${pkgs.tzdata}/share/zoneinfo $root/usr/share/zoneinfo
    cp -rL --no-preserve=mode ${pkgs.kbd}/share/{keymaps,consolefonts} $root/usr/share/
    mkdir -p $root/usr/share/X11 $root/etc/ssl
    cp -rL --no-preserve=mode ${pkgs.xkeyboard_config}/share/X11/xkb $root/usr/share/X11/xkb
    cp -rL --no-preserve=mode ${pkgs.cacert}/etc/ssl/certs $root/etc/ssl/certs
    cp --no-preserve=mode ${pkgs.openssl.out}/etc/ssl/openssl.cnf $root/etc/ssl/openssl.cnf
    cp -r --no-preserve=mode ${pkgs.tgt}/etc/tgt ${programs.dfuzzer}/etc/dfuzzer.conf $root/etc/
    # The descriptions by which systemd-vmspawn finds OVMF. They name the files in QEMU's store path.
    mkdir -p $root/usr/share/qemu
    cp -r --no-preserve=mode ${qemu}/share/qemu/firmware $root/usr/share/qemu/firmware
    # test-recurse-dir walks through the manual pages.
    cp -r --no-preserve=mode ${pkgs.util-linux.man}/share/man $root/usr/share/man
    # What libdw.pc requires.
    mkdir -p $root/usr/lib/pkgconfig
    cp --no-preserve=mode ${pkgs.elfutils.dev}/lib/pkgconfig/{libdw,libelf}.pc ${pkgs.xz.dev}/lib/pkgconfig/liblzma.pc \
      ${pkgs.zlib.dev}/share/pkgconfig/zlib.pc ${pkgs.zstd.dev}/lib/pkgconfig/libzstd.pc $root/usr/lib/pkgconfig/
    mkdir -p $root/usr/lib/locale
    cp --no-preserve=mode ${locales}/lib/locale/locale-archive $root/usr/lib/locale/
    cp -r --no-preserve=mode ${pkgs.glibc}/lib/locale/C.utf8 $root/usr/lib/locale/

    for f in ${pkgs.polkit.out}/share/dbus-1/system.d/*.conf; do cp $f $root/usr/share/dbus-1/system.d/; done
    for f in ${pkgs.polkit.out}/share/dbus-1/system-services/*.service; do cp $f $root/usr/share/dbus-1/system-services/; done
    printf '[Unit]\nDescription=Authorization Manager\n\n[Service]\nType=notify\nBusName=org.freedesktop.PolicyKit1\nExecStart=${pkgs.polkit.out}/lib/polkit-1/polkitd --no-debug\nUser=polkituser\n' >$root/usr/lib/systemd/system/polkit.service

    # What mkosi adds: its own extras, and the images it builds alongside.
    cp -r --no-preserve=ownership,mode ${src}/mkosi.extra.common/. ${src}/mkosi.extra/. $root/
    chmod +x $root/usr/lib/systemd/coverage-forwarder
    cp ${fixtures}/share/* $root/usr/share/
    # install(1) leaves an ACL behind under fakeroot that nobody but root passes.
    mkdir -p $root/usr/lib/verity.d
    cp ${fixtures}/share/mkosi.crt $root/usr/lib/verity.d/
    cp -a --no-preserve=ownership ${fixtures}/template $root/usr/share/TEST-13-NSPAWN-container-template
    chmod -R u+w $root/usr/share/TEST-13-NSPAWN-container-template
    cp ${esp}/signed/* $root/usr/lib/systemd/boot/efi/
    # The PKCS#11 token of mkosi/mkosi.postinst.chroot.
    mkdir -p $root/usr/lib/softhsm $root/usr/share/p11-kit/modules $root/etc/pkcs11/modules
    cp -r --no-preserve=mode ${fixtures}/tokens $root/usr/lib/softhsm/tokens
    printf 'module: ${pkgs.softhsm}/lib/softhsm/libsofthsm2.so\n' >$root/usr/share/p11-kit/modules/softhsm2.module
    ln -s /usr/share/p11-kit/modules/softhsm2.module $root/etc/pkcs11/modules/

    cp ${tree.osRelease} $root/usr/lib/os-release
    ln -sfn ../usr/lib/os-release $root/etc/os-release
    printf 'root::19000:0:99999:7:::\nbin:!*:19000::::::\ndaemon:!*:19000::::::\nnobody:!*:19000::::::\n' >$root/etc/shadow
    printf 'root:::\nbin:!*::\ndaemon:!*::\nnobody:!*::\n' >$root/etc/gshadow
    chmod 0000 $root/etc/shadow $root/etc/gshadow
    : >$root/etc/fstab
    echo uninitialized >$root/etc/machine-id

    # The offline steps a package manager's hooks would run, with upstream's
    # own tools so that both variants start from the same state.
    tool=${pristine}/usr/bin
    $tool/systemd-sysusers --root=$root
    $tool/systemctl --quiet --root=$root preset-all
    $tool/systemctl --quiet --root=$root --global preset-all
    $tool/journalctl --root=$root --update-catalog
    $tool/systemd-hwdb --root=$root --usr update
    rm -rf $root/var/log/journal
    touch -r $root/usr $root/etc/.updated $root/var/.updated

    # It would date all files back to 1980, and with them clock-epoch.
    env -u SOURCE_DATE_EPOCH mkfs.ext4 -q -L root -d $root root.ext4 8G
    BUILD
    fakeroot bash build.sh $PWD/root

    # mkosi.repart/: an ESP, a spare 498M data partition, and the root.
    truncate -s 9800M disk.raw
    sfdisk --quiet disk.raw <<EOF
    label: gpt
    size=1024M, type=C12A7328-F81F-11D2-BA4B-00A0C93EC93B, name=esp
    size=498M, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name=linux-generic
    size=8192M, type=4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709, name=root-x86-64, uuid=5f1a6ea1-4ba8-4c1b-9b4d-0f5b6e0b0a11
    EOF
    mkfs.vfat -F 32 -n ESP -C esp.vfat 1048576 >/dev/null
    mcopy -s -i esp.vfat ${esp}/esp/* ::
    mkfs.ext4 -q data.ext4 498M
    dd if=esp.vfat of=disk.raw bs=1M seek=1 conv=notrunc,sparse status=none
    dd if=data.ext4 of=disk.raw bs=1M seek=1025 conv=notrunc,sparse status=none
    dd if=root.ext4 of=disk.raw bs=1M seek=1523 conv=notrunc,sparse status=none
    qemu-img convert -f raw -O qcow2 disk.raw $out
  ''
