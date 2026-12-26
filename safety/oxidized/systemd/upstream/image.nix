# The disk image upstream's integration tests boot, assembled from Nix packages
# instead of by mkosi. Follows mkosi/mkosi.conf in the systemd source: a merged
# /usr, upstream's units, presets and sysusers, and the same partition layout.
{
  pkgs,
  kernelPackages,
  # Upstream systemd, from ./systemd.nix.
  pristine,
  # A directory of binaries that replace upstream's of the same name.
  overlay ? null,
}: let
  tree = import ./tree.nix {inherit pkgs pristine overlay;};
  fixtures = import ./fixtures.nix {inherit pkgs pristine;};
  src = "${pristine.src}/mkosi";
  modules = pkgs.aggregateModules [(kernelPackages.kernel.modules or kernelPackages.kernel)];
  initrd = import ./initrd.nix {inherit pkgs pristine tree modules;};

  # nixpkgs points the broker at NixOS paths.
  dbus-broker = pkgs.dbus-broker.overrideAttrs (old: {
    patches = builtins.filter (p: baseNameOf (toString p) != "paths.patch") old.patches;
  });

  python = pkgs.python3.withPackages (ps: with ps; [packaging pexpect psutil]);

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
    cryptsetup
    curl
    dbus
    dbus-broker
    diffutils
    dnsmasq
    dosfstools
    e2fsprogs
    elfutils
    erofs-utils
    file
    findutils
    gawk
    getent
    glibc
    gnugrep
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
    polkit
    procps
    psmisc
    python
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
    swtpm
    tgt
    tpm2-tools
    pkgs.tree # not ours
    util-linux
    which
    wireguard-tools
    xfsprogs
    xz
    zsh
    zstd
  ]);

  # /nix/store as a read-only file system.
  store =
    pkgs.runCommand "systemd-test-store.erofs" {
      nativeBuildInputs = with pkgs; [erofs-utils gnutar];
    } ''
      tar -c -f store.tar --sort=name --owner=0 --group=0 --mode=u+w,a+rX \
        --transform='s,^/*nix/store/,,S' --absolute-names \
        -T ${tree.closure (tools ++ [modules] ++ (with pkgs; [tzdata cacert xkeyboard_config]))}
      (cd ${tree.storeLinks} && find . -type l -printf '%P\n') >links
      tar -r -f store.tar --owner=0 --group=0 -C ${tree.storeLinks} -T links
      mkfs.erofs --quiet --tar=f $out store.tar
    '';
in
  pkgs.runCommand "systemd-test-image.qcow2" {
    nativeBuildInputs = with pkgs; [e2fsprogs dosfstools mtools fakeroot patchelf qemu-utils util-linux];
    __structuredAttrs = true;
    unsafeDiscardReferences.out = true;
    passthru = {inherit store modules fixtures initrd;};
  } ''
    cat >build.sh <<'BUILD'
    set -eu
    shopt -s nullglob
    root=$1
    ${tree.base}
    mkdir -p $root/{boot,efi,home,mnt,srv} $root/usr/local/{bin,sbin,lib,share} $root/var/{cache,lib,log,tmp}
    chmod 1777 $root/var/tmp
    cp -r --no-preserve=ownership,mode ${./files}/. $root/
    chmod +x $root/usr/lib/systemd/test-report.sh
    ${tree.install tools}
    ${tree.relocate}
    # A wrapper that finds its modules by its own path.
    ln -sfn ${python}/bin/python3 $root/usr/bin/python3

    for name in unix_chkpwd su passwd pkexec newuidmap newgidmap; do
      chmod 4755 $root/usr/bin/$name
    done
    # Nix's glibc keeps the cache in its store path.
    rm -f $root/usr/bin/ldconfig
    printf '#!/bin/sh\nexec ${pkgs.glibc.bin}/bin/ldconfig -C /etc/ld.so.cache -f /etc/ld.so.conf "$@"\n' >$root/usr/bin/ldconfig
    chmod 0755 $root/usr/bin/ldconfig

    ln -s ${modules}/lib/modules $root/usr/lib/modules
    ln -s ${pkgs.tzdata}/share/zoneinfo $root/usr/share/zoneinfo
    ln -sfn ${pkgs.kbd}/share/keymaps $root/usr/share/keymaps
    ln -sfn ${pkgs.kbd}/share/consolefonts $root/usr/share/consolefonts
    mkdir -p $root/usr/share/X11 $root/etc/ssl
    ln -s ${pkgs.xkeyboard_config}/share/X11/xkb $root/usr/share/X11/xkb
    ln -s ${pkgs.cacert}/etc/ssl/certs $root/etc/ssl/certs
    ln -s ${pkgs.openssl.out}/etc/ssl/openssl.cnf $root/etc/ssl/openssl.cnf

    for f in ${pkgs.polkit.out}/share/dbus-1/system.d/*.conf; do cp $f $root/usr/share/dbus-1/system.d/; done
    for f in ${pkgs.polkit.out}/share/dbus-1/system-services/*.service; do cp $f $root/usr/share/dbus-1/system-services/; done
    printf '[Unit]\nDescription=Authorization Manager\n\n[Service]\nType=notify\nBusName=org.freedesktop.PolicyKit1\nExecStart=${pkgs.polkit.out}/lib/polkit-1/polkitd --no-debug\nUser=polkituser\n' >$root/usr/lib/systemd/system/polkit.service

    # What mkosi adds: its own extras, and the images it builds alongside.
    cp -r --no-preserve=ownership,mode ${src}/mkosi.extra.common/. ${src}/mkosi.extra/. $root/
    chmod +x $root/usr/lib/systemd/coverage-forwarder
    cp ${fixtures}/share/* $root/usr/share/
    install -D -m 0644 ${fixtures}/share/mkosi.crt $root/usr/lib/verity.d/mkosi.crt
    cp -a ${fixtures}/template $root/usr/share/TEST-13-NSPAWN-container-template
    chmod -R u+w $root/usr/share/TEST-13-NSPAWN-container-template

    install -m 0644 ${tree.osRelease} $root/usr/lib/os-release
    ln -sfn ../usr/lib/os-release $root/etc/os-release
    printf 'root::19000:0:99999:7:::\nnobody:!*:19000::::::\n' >$root/etc/shadow
    printf 'root:::\nnobody:!*::\n' >$root/etc/gshadow
    chmod 0000 $root/etc/shadow $root/etc/gshadow
    : >$root/etc/fstab
    : >$root/etc/machine-id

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

    mke2fs -q -t ext4 -L root -O quota -d $root root.ext4 8G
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
    mke2fs -q -t ext4 data.ext4 498M
    dd if=esp.vfat of=disk.raw bs=1M seek=1 conv=notrunc,sparse status=none
    dd if=data.ext4 of=disk.raw bs=1M seek=1025 conv=notrunc,sparse status=none
    dd if=root.ext4 of=disk.raw bs=1M seek=1523 conv=notrunc,sparse status=none
    qemu-img convert -f raw -O qcow2 disk.raw $out
  ''
