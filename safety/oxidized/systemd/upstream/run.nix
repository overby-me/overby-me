# Boots ./image.nix into upstream's integration tests.
{
  pkgs,
  # From ./image.nix or ./fedora, with what goes with it.
  image,
  pristine,
}: let
  inherit (pkgs) lib;

  # Copies the tree of --patch into the root file system.
  patchInitrd = pkgs.makeInitrd {
    contents = [
      {
        object = pkgs.writeScript "init" ''
          #!${pkgs.pkgsStatic.busybox}/bin/sh
          export PATH=${pkgs.pkgsStatic.busybox}/bin
          set -e
          mkdir -p /dev /sysroot
          mount -t devtmpfs devtmpfs /dev
          mount -t ext4 /dev/vda3 /sysroot
          tar -x -f /dev/vdb -C /sysroot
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
    "uefi-secure-boot/OVMF_VARS.fd" = image.firmwareVariables;
  };
  vsock-device = pkgs.vhost-device-vsock.overrideAttrs (old: {
    patches = (old.patches or []) ++ [./patches/vhost-device-vsock-idle-connections.patch];
  });
  relay = pkgs.runCommandCC "relay" {nativeBuildInputs = [pkgs.rustc];} ''
    mkdir -p $out/bin
    rustc --edition 2024 -O -o $out/bin/relay ${./relay.rs}
  '';
  # Takes one connection of the guest's journald, for the socat of run.nu.
  relayJournal = pkgs.writeShellScript "relay-journal" ''
    # socat sends it when the guest is gone, but the relay may not be done yet.
    trap "" TERM
    touch shm/journal.$$
    set -o pipefail
    relay 256 shm/held-up.$$ | socat -t 600 - UNIX-CONNECT:shm/journal.sock || touch shm/lost.$$
    rm shm/journal.$$
  '';
  path = with pkgs; [bash coreutils cpio findutils gawk gnugrep gnused gnutar mtools nushell qemu_kvm relay socat swtpm util-linux vsock-device zstd];
in rec {
  # boot NAME OUTPUT-DIRECTORY [--match-subtest RE] [--match-testcase RE] [--timeout SECONDS]
  boot = pkgs.writeShellScript "boot-systemd-test" ''
    export PATH=${lib.makeBinPath path}
    name=$1 out=$(realpath -m "$2")
    shift 2
    mkdir -p "$out"
    work=$(mktemp -d)
    # For what must not wait for a busy disk.
    shm=$(mktemp -d -p /dev/shm)
    trap 'cp "$shm"/*.txt "$out"/ 2>/dev/null; rm -rf "$work" "$shm"' EXIT
    cd "$work"
    ln -s "$shm" shm
    export HOME=$work
    setpriv --pdeathsig TERM nu --no-config-file ${./run.nu} ${pristine}/integration-tests.json "$name" "$out" \
      --systemd ${pristine}/usr \
      --source ${pristine.src} \
      --image ${image} \
      --fixtures ${image.fixtures} \
      --firmware ${firmware} \
      --kernel ${image.kernel} \
      --initrd ${image.initrd} \
      --root ${image.root} ${lib.optionalString image.needsInitrd "--need-initrd"} \
      --patch-initrd ${patchInitrd}/initrd \
      --patch-check ${./patch} \
      --build-uki ${image.buildUki} \
      --relay-journal ${relayJournal} \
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
    # A tree that is copied over the image, with an entry in ../docs/TEST-OVERRIDES.md if it changes a test.
    patch ? null,
  }:
    pkgs.runCommand "systemd-upstream-${checkName}" {requiredSystemFeatures = ["kvm"];} ''
      ${boot} ${name} $out --match-subtest ${lib.escapeShellArg subtest} --match-testcase ${lib.escapeShellArg testcase} \
        ${lib.optionalString (patch != null) "--patch ${patch}"}
    '';
}
