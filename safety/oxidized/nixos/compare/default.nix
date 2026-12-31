{pkgs}: let
  path = pkgs.lib.makeBinPath;
in
  pkgs.runCommand "oxidized-nixos-compare" {nativeBuildInputs = [pkgs.nushell pkgs.zstd];} ''
    HOME=$TMPDIR nu --no-config-file ${./.}/compare.nu \
      ${path (with pkgs; [gnugrep gnused gawk gnutar gzip xz])} \
      ${path (with pkgs; [oxidized-grep oxidized-sed oxidized-awk oxidized-tar oxidized-gzip oxidized-xz])}
    touch $out
  ''
