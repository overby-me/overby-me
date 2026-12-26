# Boots ./image.nix into upstream's integration tests.
{
  pkgs,
  image,
  pristine,
}: let
  inherit (pkgs) lib;
  inherit (image.passthru) esp fixtures initrd kernel;

  # Copies the tree of --patch into the root file system.
  patchInitrd = pkgs.makeInitrd {
    contents = [
      {
        object = pkgs.writeScript "init" ''
          #!${pkgs.pkgsStatic.busybox}/bin/sh
          export PATH=${pkgs.pkgsStatic.busybox}/bin
          set -e
          mkdir -p /dev /patch /sysroot
          mount -t devtmpfs devtmpfs /dev
          mount -t ext4 /dev/vda3 /sysroot
          mount -t erofs -o ro /dev/vdb /patch
          cp -a /patch/. /sysroot/
          touch -r /sysroot/usr /sysroot/etc/.updated /sysroot/var/.updated
          umount /sysroot
          echo patched the image
          poweroff -f
        '';
        symlink = "/init";
      }
    ];
  };
  firmware = pkgs.linkFarm "systemd-test-firmware" {
    "uefi/OVMF_CODE.fd" = pkgs.OVMF.firmware;
    "uefi/OVMF_VARS.fd" = pkgs.OVMF.variables;
    "uefi-secure-boot/OVMF_CODE.fd" = pkgs.OVMFFull.firmware;
    "uefi-secure-boot/OVMF_VARS.fd" = "${esp}/OVMF_VARS.fd";
  };
  vsock-device = pkgs.vhost-device-vsock.overrideAttrs (old: {
    patches = (old.patches or []) ++ [./patches/vhost-device-vsock-idle-connections.patch];
  });
  path = with pkgs; [erofs-utils bash coreutils cpio findutils gawk gnused mtools nushell qemu_kvm socat swtpm util-linux vsock-device zstd];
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
    setpriv --pdeathsig TERM nu --no-config-file ${./run.nu} ${pristine}/integration-tests.json "$name" "$out" \
      --systemd ${pristine}/usr \
      --source ${pristine.src} \
      --image ${image} \
      --fixtures ${fixtures} \
      --firmware ${firmware} \
      --kernel ${kernel}/bzImage \
      --initrd ${initrd} \
      --patch-initrd ${patchInitrd}/initrd \
      --patch-check ${./patch} \
      --build-uki ${esp.buildUki} \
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
