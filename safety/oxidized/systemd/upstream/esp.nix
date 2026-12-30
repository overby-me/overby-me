# What mkosi puts into the EFI system partition: systemd-boot with the keys to
# enroll for Secure Boot, and a unified kernel image that is signed for Secure
# Boot and carries signed predictions of its PCR values. Also the variables of
# a firmware that has the keys already, which mkosi calls
# FirmwareVariables=custom. systemd-boot would enroll them by itself, but that
# takes a restart, and a minute if there is a TPM.
{
  pkgs,
  pristine,
  # Whose ukify makes the images, see ./uki.nix.
  uki,
  tree,
  fixtures,
  kernel,
  initrd,
}: let
  systemd = "${pristine}/usr/lib/systemd";
  key = "${fixtures}/share/mkosi.key";
  certificate = "${fixtures}/share/mkosi.crt";

  inherit
    (import ./uki.nix {
      inherit pkgs pristine fixtures;
      systemd = uki;
      linux = "${kernel}/bzImage";
      inherit (tree) osRelease;
      uname = kernel.modDirVersion;
    })
    ukify
    buildUki
    ;
in
  pkgs.runCommand "systemd-test-esp" {
    nativeBuildInputs = [pkgs.python3Packages.virt-firmware];
    passthru = {inherit buildUki;};
  } ''
    # The parts of the image that `bootctl install` looks at.
    mkdir -p root/{boot/EFI/Linux,boot/loader/addons,efi,etc,usr/lib/systemd/boot/efi} $out/signed
    cp ${tree.osRelease} root/usr/lib/os-release
    ln -s ../usr/lib/os-release root/etc/os-release
    for boot in ${systemd}/boot/efi/*.efi; do
      signed=root/usr/lib/systemd/boot/efi/$(basename $boot).signed
      ${systemd}/systemd-sbsign sign --private-key=${key} --certificate=${certificate} --output=$signed $boot
      cp $boot root/usr/lib/systemd/boot/efi/
      cp $signed $out/signed/
    done
    SYSTEMD_ESP_PATH=/efi SYSTEMD_XBOOTLDR_PATH=/boot ${pristine}/usr/bin/bootctl install \
      --root=$PWD/root --install-source=image --all-architectures --no-variables \
      --secure-boot-auto-enroll=yes --private-key=${key} --certificate=${certificate}
    rm -f root/efi/loader/random-seed

    ${buildUki} $PWD/root/boot/EFI/Linux/systemd-test-${kernel.modDirVersion}.efi ${initrd}

    # mkosi/mkosi.finalize
    ${ukify} --stub=${systemd}/boot/efi/addonx64.efi.stub --cmdline=addonfoobar \
      --output=root/boot/loader/addons/test.addon.efi

    virt-fw-vars --input ${pkgs.OVMFFull.variables} --output $out/OVMF_VARS.fd --enroll-cert ${certificate} \
      --add-db OvmfEnrollDefaultKeys ${certificate} --no-microsoft --secure-boot

    # mkosi/mkosi.repart/00-esp.conf
    mkdir $out/esp
    cp -r --no-preserve=mode root/boot/. root/efi/. $out/esp/
  ''
