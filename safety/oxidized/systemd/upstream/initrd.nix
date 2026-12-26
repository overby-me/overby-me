# An initrd with systemd as its init, following mkosi/mkosi.initrd.conf.
{
  pkgs,
  pristine,
  tree,
  modules,
}: let
  src = "${pristine.src}/mkosi";
  tools = tree.runtimeOutputs (with pkgs; [
    tree.bash
    btrfs-progs
    coreutils
    cryptsetup
    dosfstools
    e2fsprogs
    findutils
    gnugrep
    gnused
    gnutar
    kmod
    lvm2
    swtpm
    util-linux
  ]);
  kernelModules = pkgs.makeModulesClosure {
    kernel = modules;
    firmware = pkgs.runCommand "no-firmware" {} "mkdir -p $out/lib/firmware";
    rootModules = [
      "virtio_pci"
      "virtio_blk"
      "virtio_scsi"
      "virtio_console"
      "virtio_rng"
      "vmw_vsock_virtio_transport"
      "quota_v2"
      "ext4"
      "erofs"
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
      "tpm_tis"
      "tpm_crb"
      "qemu_fw_cfg"
      "configfs"
      "fuse"
    ];
  };
in
  pkgs.runCommand "systemd-test-initrd" {
    nativeBuildInputs = with pkgs; [cpio zstd fakeroot patchelf];
  } ''
    cat >build.sh <<'BUILD'
    set -eu
    shopt -s nullglob
    root=$1
    ${tree.base}
    rm -rf $root/usr/lib/systemd/{tests,boot} $root/usr/share/{doc,locale,bash-completion,zsh} $root/usr/include
    ${tree.install tools}
    ${tree.relocate}
    # The kernel starts /init.
    ln -s usr/lib/systemd/systemd $root/init
    cp -r --no-preserve=ownership ${kernelModules}/lib/modules $root/usr/lib/modules
    cp -r --no-preserve=ownership,mode ${src}/mkosi.extra.common/. $root/
    cp -r --no-preserve=ownership,mode ${src}/mkosi.initrd.conf/mkosi.extra/. $root/
    chmod +x $root/shutdown $root/usr/lib/systemd/coverage-forwarder

    install -m 0644 ${tree.osRelease} $root/usr/lib/os-release
    ln -sfn ../usr/lib/os-release $root/etc/os-release
    ln -sfn ../usr/lib/os-release $root/etc/initrd-release
    printf 'root:x:0:0:root:/root:/bin/bash\nnobody:x:65534:65534:nobody:/:/usr/bin/nologin\n' >$root/etc/passwd
    printf 'root:x:0:\nnobody:x:65534:\n' >$root/etc/group
    : >$root/etc/machine-id

    # The image keeps /nix/store on a file system of its own.
    cat >$root/usr/lib/systemd/system/sysroot-nix-store.mount <<EOF
    [Unit]
    Description=Tools of the test image
    DefaultDependencies=no
    After=sysroot.mount
    Requires=sysroot.mount
    Before=initrd-root-fs.target

    [Mount]
    What=/dev/disk/by-id/virtio-store
    Where=/sysroot/nix/store
    Type=erofs
    Options=ro
    EOF
    mkdir -p $root/usr/lib/systemd/system/initrd-root-fs.target.requires
    ln -s ../sysroot-nix-store.mount $root/usr/lib/systemd/system/initrd-root-fs.target.requires/

    ${pristine}/usr/bin/systemd-sysusers --root=$root
    ${pristine}/usr/bin/systemd-hwdb --root=$root --usr update
    rm -rf $root/usr/lib/udev/hwdb.d
    (cd $root && find . -print0 | sort -z | cpio --quiet -o -H newc -R +0:+0 --reproducible --null) | zstd -T0 -3 >$out
    BUILD
    fakeroot bash build.sh $PWD/root
  ''
