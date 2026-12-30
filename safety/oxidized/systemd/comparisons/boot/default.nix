# systemd-boot and systemd-stub in virtual machines, upstream's and ours with the same disks, variables and keys: see ./compare.nu.
#
# `tools` has all that it needs, to run it by hand.
{
  pkgs,
  # Root directories with both, whose prefix is /usr.
  pristine,
  package,
  # For compare.nu, such as `--random 100`
  arguments ? [],
}: let
  inherit (pkgs) lib;
  systemd = "${pristine}/usr/lib/systemd";
  kernel = pkgs.linuxPackages_latest.kernel;

  programs = with pkgs; [
    binutils-unwrapped
    coreutils
    gnugrep
    mtools
    nushell
    python3Packages.virt-firmware
    qemu_kvm
    sbsigntool
    swtpm
    util-linux
    xorriso
  ];

  # What starts the program that is compared, and what that starts instead of a kernel.
  guest =
    pkgs.runCommand "systemd-boot-comparison-guest" {
      src = lib.fileset.toSource {
        root = ../..;
        fileset = lib.fileset.unions [../../crates/boot ./launch ./kernel.c];
      };
      nativeBuildInputs = with pkgs; [cargo lld llvmPackages.clang-unwrapped rustc];
      env.CARGO_TARGET_X86_64_UNKNOWN_UEFI_LINKER = "lld-link";
      env.CARGO_TARGET_X86_64_UNKNOWN_UEFI_RUSTFLAGS = toString [
        "--sysroot=${pkgs.callPackage ../../package/uefi-sysroot.nix {}}"
        "-C linker-flavor=lld-link -C link-arg=/entry:efi_main -C link-arg=/subsystem:efi_application"
      ];
    } ''
      mkdir $out
      export CARGO_HOME=$PWD/home CARGO_TARGET_DIR=$PWD/target
      cargo build --manifest-path $src/comparisons/boot/launch/Cargo.toml --target x86_64-unknown-uefi --release --frozen -j $NIX_BUILD_CORES
      cp target/x86_64-unknown-uefi/release/launch.efi $out/

      clang --target=x86_64-unknown-uefi -ffreestanding -fno-stack-protector -mno-red-zone -mgeneral-regs-only -mno-stack-arg-probe \
        -O2 -Wall -Wno-ignored-qualifiers -Werror -c -o kernel.obj $src/comparisons/boot/kernel.c
      # The stub gives an initrd to kernels from version 1 on.
      lld-link /entry:efi_main /subsystem:efi_application /version:6.1 /filealign:512 /debug:none /nodefaultlib /out:$out/kernel.efi kernel.obj
    '';

  # Says what a real kernel has got, on the second serial port and in the format of ./kernel.c.
  init = pkgs.writeText "init" ''
    #!/busybox sh
    b=/busybox
    $b mkdir -p /dev /proc /sys /efivars
    $b mount -t proc proc /proc; $b mount -t sysfs sys /sys; $b mount -t devtmpfs dev /dev
    $b mount -t securityfs security /sys/kernel/security
    $b insmod /efivarfs.ko; $b mount -t efivarfs efivarfs /efivars
    exec >/dev/ttyS1 2>&1
    hex() { $b hexdump -ve '1/1 "%02x"' "$1"; }
    echo @@KERNEL
    echo "@linux-options $(hex /proc/cmdline)"
    cd /
    $b find . -xdev ! -path './dev*' ! -path './proc*' ! -path './sys*' ! -path './efivars*' ! -path . -exec $b stat -c '@linux-file %n %a %u:%g %s %F' {} + | $b sort
    $b find . -xdev -type f ! -path './efivars*' ! -name boot-secret -exec $b sha256sum {} + | $b sed 's/^/@linux-file /' | $b sort -k3
    for i in 1 2 3 5 7 8 11 12 13; do
      [ ! -e /sys/class/tpm/tpm0 ] || echo "@linux-pcr $i $($b cat /sys/class/tpm/tpm0/pcr-sha256/$i)"
    done
    for v in /efivars/*-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f; do
      data=$(hex "$v") name=''${v##*/}
      echo "@var ''${name%%-*} ''${data:1:1} ''${data:8}"
    done
    [ ! -e /sys/kernel/security/tpm0 ] || echo "@log $(hex /sys/kernel/security/tpm0/binary_bios_measurements)"
    # Without the times and addresses
    $b dmesg | $b grep -iE 'secure boot|loaded initrd|initrd|initramfs|random: crng' | $b sed 's/^[^]]*] //; s/0x[0-9a-f]*/X/g; s/^/@linux-says /'
    echo @@END
    $b poweroff -f
  '';

  tools =
    pkgs.runCommand "systemd-boot-comparison-tools" {
      nativeBuildInputs = programs ++ (with pkgs; [cpio openssl xz zstd]);
      passthru = {inherit guest;};
    } ''
      mkdir -p $out/bin $out/tpm
      ln -s ${pkgs.buildEnv {
        name = "programs";
        paths = map lib.getBin programs;
        pathsToLink = ["/bin"];
        ignoreCollisions = true;
      }}/bin/* $out/bin/
      ln -sf ${pkgs.pkgsStatic.busybox}/bin/busybox $out/bin/busybox
      ln -s ${guest}/* ${pkgs.edk2-uefi-shell}/shell.efi $out/
      ln -s ${pkgs.OVMFFull.firmware} $out/OVMF_CODE.fd
      ln -s ${pkgs.OVMFFull.variables} $out/OVMF_VARS.fd

      openssl req -new -x509 -newkey rsa:2048 -nodes -days 36500 -subj "/CN=systemd-boot comparison/" \
        -addext basicConstraints=critical,CA:TRUE -keyout $out/key -out $out/certificate
      virt-fw-vars --input ${pkgs.OVMFFull.variables} --output $out/OVMF_VARS.keys.fd --enroll-cert $out/certificate \
        --add-db OvmfEnrollDefaultKeys $out/certificate --no-microsoft --secure-boot
      # The files with which systemd-boot enrolls these keys itself
      mkdir -p root/{efi,etc,usr/lib/systemd/boot/efi}
      echo ID=test >root/etc/os-release
      cp ${systemd}/boot/efi/systemd-bootx64.efi root/usr/lib/systemd/boot/efi/
      SYSTEMD_ESP_PATH=/efi SYSTEMD_RELAX_ESP_CHECKS=1 ${pristine}/usr/bin/bootctl install --root=$PWD/root --install-source=image \
        --no-variables --secure-boot-auto-enroll=yes --private-key=$out/key --certificate=$out/certificate
      cp -r root/efi/loader/keys/auto $out/keys

      # With which banks a TPM begins is up to its state.
      # The names have no comma, since swtpm would take what is behind it for an option.
      for banks in sha256 sha1-sha256-sha384; do
        mkdir $out/tpm/$banks
        swtpm_setup --tpm2 --tpmstate $out/tpm/$banks --pcr-banks ''${banks//-/,} --config /dev/null \
          --profile-name=custom --profile-remove-disabled=check
        rm -f $out/tpm/$banks/.lock
      done

      # Upstream's data for test-bcd.c
      mkdir $out/bcd
      for f in ${../../crates/boot/src/tests/test-bcd}/*.zst; do
        zstd -d -o $out/bcd/$(basename $f .zst) $f
      done

      ln -s ${kernel}/bzImage $out/linux
      mkdir initrd
      cp ${pkgs.pkgsStatic.busybox}/bin/busybox initrd/
      cp ${init} initrd/init
      xz -dc ${kernel.modules or kernel}/lib/modules/${kernel.modDirVersion}/kernel/fs/efivarfs/efivarfs.ko.xz >initrd/efivarfs.ko
      chmod 755 initrd/{init,busybox}
      (cd initrd; find . -mindepth 1 | sort | cpio -o -H newc -R 0:0 --reproducible) >$out/linux-initrd
    '';
in
  pkgs.runCommand "oxidized-systemd-comparisons-boot" {
    requiredSystemFeatures = ["kvm"];
    nativeBuildInputs = [pkgs.nushell];
    passthru = {inherit tools;};
  } ''
    mkdir $out
    set -o pipefail
    nu --no-config-file ${./.}/compare.nu --tools ${tools} --reference ${pristine} --ours ${package} --jobs $((NIX_BUILD_CORES / 3 + 1)) \
      ${toString arguments} | tee $out/log
  ''
