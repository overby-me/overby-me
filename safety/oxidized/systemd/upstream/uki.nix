# Makes unified kernel images as mkosi does: signed for Secure Boot, with signed predictions of their PCR values, and with the profiles
# of mkosi/mkosi.uki-profiles.
{
  pkgs,
  pristine,
  # Whose ukify makes them, and whose programs it calls. The stubs are upstream's.
  systemd ? pristine,
  fixtures,
  # Paths of the kernel and its os-release, and its version.
  linux,
  osRelease,
  uname,
}: let
  mkosi = "${pristine.src}/mkosi";
  stubs = "${pristine}/usr/lib/systemd/boot/efi";
  tools = "${systemd}/usr/lib/systemd";
  key = "${fixtures}/share/mkosi.key";
  certificate = "${fixtures}/share/mkosi.crt";

  ukify = pkgs.writeShellScript "ukify" ''
    export PATH=${pkgs.lib.makeBinPath [(pkgs.python3.withPackages (ps: with ps; [cryptography pefile]))]}:$PATH
    # Upstream's is a script, whose interpreter is not where it says.
    interpreter=()
    [ "$(head -c 2 ${tools}/ukify)" != '#!' ] || interpreter=(python3)
    exec "''${interpreter[@]}" ${tools}/ukify build --tools=${tools} --efi-arch=x64 \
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
      ${ukify} --stub=${stubs}/addonx64.efi.stub --profile=@$name.profile \
        --cmdline=@$name.cmdline --output=$name.efi
      arguments+=(--join-profile=$name.efi)
    done
    printf '%s\0' "$(<${fixtures}/cmdline)" >$work/cmdline
    ${ukify} --stub=${stubs}/linuxx64.efi.stub --sign-kernel \
      --os-release=@${osRelease} --uname=${uname} --cmdline=@$work/cmdline \
      --linux=${linux} "''${arguments[@]}" \
      --pcr-banks=sha256 --pcr-private-key=${key} --sign-initrd-pcrs --output="$output"
  '';
in {
  inherit ukify buildUki;
}
