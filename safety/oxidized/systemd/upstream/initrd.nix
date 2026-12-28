# An initrd with systemd as its init, following mkosi/mkosi.initrd.conf.
{
  pkgs,
  pristine,
  systemd,
  tree,
  kernel,
}: let
  src = "${pristine.src}/mkosi";
  tools = tree.runtimeOutputs (with pkgs; [
    tree.bash
    btrfs-progs
    coreutils
    tree.cryptsetup
    dosfstools
    e2fsprogs
    findutils
    gnugrep
    gnused
    gnutar
    # swtpm makes certificates with these.
    gnutls
    openssl
    kmod
    lvm2
    tree.swtpm
    tpm2-tools
    util-linux
  ]);
  kernelModules = pkgs.makeModulesClosure {
    kernel = kernel.modules or kernel;
    firmware = pkgs.runCommand "no-firmware" {} "mkdir -p $out/lib/firmware";
    rootModules = [
      "virtio_rng"
      "vmw_vsock_virtio_transport"
      "vfat"
      "nls_cp437"
      "nls_iso8859-1"
      "loop"
      "overlay"
      "autofs4"
      "dm_mod"
      "dm_crypt"
      "dm_verity"
      "dm_integrity"
      "aesni_intel"
      "efivarfs"
      "efi_pstore"
      "tpm_vtpm_proxy"
      "qemu_fw_cfg"
      "configfs"
      "fuse"
    ];
  };
in
  pkgs.runCommand "systemd-test-initrd" {
    nativeBuildInputs = with pkgs; [binutils cpio zstd fakeroot patchelf];
  } ''
    cat >build.sh <<'BUILD'
    set -eu
    shopt -s nullglob
    root=$1
    ${tree.base}
    rm -rf $root/usr/lib/systemd/{tests,boot} $root/usr/share/{doc,locale,bash-completion,zsh} $root/usr/include
    ${tree.install tools (tools ++ [systemd])}
    ${tree.relocate}
    # openssl(1) insists on its configuration.
    mkdir -p $root${pkgs.openssl.out}/etc/ssl
    cp ${pkgs.openssl.out}/etc/ssl/openssl.cnf $root${pkgs.openssl.out}/etc/ssl/
    # The firmware measures all of this at every boot.
    find $root/usr/bin $root/usr/lib -type f \( -perm -u+x -o -name '*.so*' \) -print0 |
      xargs -0 -P $NIX_BUILD_CORES -n 16 strip --strip-debug 2>/dev/null || true
    # Without a cache ldconfig.service wants to make one, which takes ldconfig.
    ${pkgs.glibc.bin}/bin/ldconfig -X -r $root -C /etc/ld.so.cache /usr/lib
    # The kernel starts /init.
    ln -s usr/lib/systemd/systemd $root/init
    cp -r --no-preserve=ownership ${kernelModules}/lib/modules $root/usr/lib/modules
    cp -r --no-preserve=ownership,mode ${src}/mkosi.extra.common/. $root/
    cp -r --no-preserve=ownership,mode ${src}/mkosi.initrd.conf/mkosi.extra/. $root/
    chmod +x $root/shutdown $root/usr/lib/systemd/coverage-forwarder

    cp ${tree.osRelease} $root/usr/lib/os-release
    ln -sfn ../usr/lib/os-release $root/etc/os-release
    ln -sfn ../usr/lib/os-release $root/etc/initrd-release
    printf 'root:x:0:0:root:/root:/bin/bash\nnobody:x:65534:65534:nobody:/:/usr/bin/nologin\n' >$root/etc/passwd
    printf 'root:x:0:\nnobody:x:65534:\n' >$root/etc/group
    : >$root/etc/machine-id

    ${pristine}/usr/bin/systemd-sysusers --root=$root
    ${pristine}/usr/bin/systemd-hwdb --root=$root --usr update
    rm -rf $root/usr/lib/udev/hwdb.d
    (cd $root && find . -print0 | sort -z | cpio --quiet -o -H newc -R +0:+0 --reproducible --null) | zstd -T0 -12 --long=27 >$out
    BUILD
    fakeroot bash build.sh $PWD/root
  ''
