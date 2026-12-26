# What mkosi puts into the EFI system partition: systemd-boot with the keys to
# enroll for Secure Boot, and a unified kernel image that is signed for Secure
# Boot and carries signed predictions of its PCR values. Also the variables of
# a firmware that has the keys already, which mkosi calls
# FirmwareVariables=custom. systemd-boot would enroll them by itself, but that
# takes a restart, and a minute if there is a TPM.
{
  pkgs,
  pristine,
  tree,
  fixtures,
  kernel,
  initrd,
}: let
  mkosi = "${pristine.src}/mkosi";
  systemd = "${pristine}/usr/lib/systemd";
  key = "${fixtures}/share/mkosi.key";
  certificate = "${fixtures}/share/mkosi.crt";

  ukify = pkgs.writeShellScript "ukify" ''
    export PATH=${pkgs.lib.makeBinPath [(pkgs.python3.withPackages (ps: with ps; [cryptography pefile]))]}:$PATH
    exec python3 ${systemd}/ukify build --tools=${systemd} --efi-arch=x64 \
      --signtool=systemd-sbsign --secureboot-private-key=${key} --secureboot-certificate=${certificate} "$@"
  '';

  # build-uki OUTPUT INITRD..., for the runner too.
  buildUki = pkgs.writeShellScript "build-uki" ''
    set -eu
    export PATH=${pkgs.lib.makeBinPath (with pkgs; [coreutils gawk gnused])}
    output=$1
    shift
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    arguments=()
    for initrd; do arguments+=("--initrd=$initrd"); done
    for profile in ${mkosi}/mkosi.uki-profiles/*.conf; do
      name=$work/$(basename $profile .conf)
      gawk '
        /^Profile=/ { on = 1; next }
        /^[^ \t]/ { on = 0 }
        on { sub(/^[ \t]+/, ""); split($0, f, "="); print f[1] "=" (f[2] ~ /[^[:alnum:]]/ ? "\"" f[2] "\"" : f[2]) }
      ' $profile >$name.profile
      printf '%s %s\0' "$(<${fixtures}/cmdline)" "$(sed -n 's/^Cmdline=//p' $profile)" >$name.cmdline
      ${ukify} --stub=${systemd}/boot/efi/addonx64.efi.stub --profile=@$name.profile \
        --cmdline=@$name.cmdline --output=$name.efi
      arguments+=(--join-profile=$name.efi)
    done
    printf '%s\0' "$(<${fixtures}/cmdline)" >$work/cmdline
    ${ukify} --stub=${systemd}/boot/efi/linuxx64.efi.stub --sign-kernel \
      --os-release=@${tree.osRelease} --uname=${kernel.modDirVersion} --cmdline=@$work/cmdline \
      --linux=${kernel}/bzImage "''${arguments[@]}" \
      --pcr-banks=sha256 --pcr-private-key=${key} --sign-initrd-pcrs --output="$output"
  '';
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
