# Boots ./image.nix into upstream's integration tests.
{
  pkgs,
  kernelPackages,
  image,
  pristine,
}: let
  inherit (pkgs) lib;

  modules = ["virtio_pci" "virtio_blk" "virtio_console" "quota_v2" "ext4" "erofs"];
  initrdModules = pkgs.makeModulesClosure {
    kernel = image.passthru.modules;
    firmware = pkgs.runCommand "no-firmware" {} "mkdir -p $out/lib/firmware";
    rootModules = modules;
  };
  # Most tests are registered to boot without an initrd, for which a kernel
  # needs its file systems built in. This one mounts them and steps aside.
  mountInitrd = pkgs.makeInitrd {
    contents = [
      {
        object = pkgs.writeScript "init" ''
          #!${pkgs.pkgsStatic.busybox}/bin/sh
          export PATH=${pkgs.pkgsStatic.busybox}/bin
          mkdir -p /proc /sys /dev /sysroot
          mount -t proc proc /proc
          mount -t sysfs sysfs /sys
          mount -t devtmpfs devtmpfs /dev
          ln -s ${initrdModules}/lib /lib
          for m in ${toString modules}; do
            modprobe $m
          done
          while [ ! -e /dev/vda3 ] || [ ! -e /dev/vdb ]; do sleep 0.1; done
          mount -t ext4 /dev/vda3 /sysroot
          mount -t erofs -o ro /dev/vdb /sysroot/nix/store
          # Freshly built programs, for trying out a change without a new image.
          for disk in /sys/block/vd*; do
            [ "$(cat $disk/serial)" = patch ] || continue
            mkdir -p /patch
            mount -t erofs -o ro /dev/$(basename $disk) /patch
            cp -a /patch/. /sysroot/
          done
          umount /proc /sys
          mount --move /dev /sysroot/dev
          exec switch_root /sysroot /usr/lib/systemd/systemd
        '';
        symlink = "/init";
      }
    ];
  };
  path = with pkgs; [erofs-utils bash coreutils gawk nushell procps qemu_kvm socat swtpm vhost-device-vsock];
in rec {
  # boot NAME OUTPUT-DIRECTORY [--match-subtest RE] [--match-testcase RE] [--timeout SECONDS]
  boot = pkgs.writeShellScript "boot-systemd-test" ''
    export PATH=${lib.makeBinPath path}
    name=$1 out=$(realpath -m "$2")
    shift 2
    mkdir -p "$out"
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    cd "$work"
    export HOME=$work
    nu --no-config-file ${./run.nu} ${pristine}/integration-tests.json "$name" "$out" \
      --source ${pristine.src} \
      --image ${image} \
      --store ${image.passthru.store} \
      --fixtures ${image.passthru.fixtures} \
      --kernel ${kernelPackages.kernel}/bzImage \
      --initrd ${image.passthru.initrd} \
      --mount-initrd ${mountInitrd}/initrd \
      "$@"
  '';

  # A derivation that only builds if the test passes.
  check = {
    # As upstream registers it, e.g. TEST-07-PID1.
    name,
    # Regular expressions for TEST_MATCH_SUBTEST and TEST_MATCH_TESTCASE, to
    # run one unit in several VMs.
    subtest ? "",
    testcase ? "",
    checkName ? name,
  }:
    pkgs.runCommand "systemd-upstream-${checkName}" {requiredSystemFeatures = ["kvm"];} ''
      ${boot} ${name} $out --match-subtest ${lib.escapeShellArg subtest} --match-testcase ${lib.escapeShellArg testcase}
    '';
}
