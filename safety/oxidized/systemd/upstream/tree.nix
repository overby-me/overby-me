# Shell fragments that lay out a distribution-style root in $root. The system
# image and the initrd are both made from them.
{
  pkgs,
  pristine,
  # A directory of binaries that replace upstream's of the same name.
  overlay,
}: let
  inherit (pkgs) lib;
in rec {
  # nixpkgs gives bash a default $PATH that leads nowhere.
  bash = pkgs.bashInteractive.overrideAttrs (old: {
    env =
      old.env
      // {
        NIX_CFLAGS_COMPILE =
          lib.replaceStrings ["/no-such-path"] ["/usr/local/sbin:/usr/local/bin:/usr/bin"] old.env.NIX_CFLAGS_COMPILE;
      };
  });

  # Every output that can hold programs or configuration.
  runtimeOutputs =
    lib.concatMap (pkg:
      map (o: pkg.${o}) (lib.subtractLists ["dev" "devdoc" "doc" "man" "info" "debug" "static" "python"] (pkg.outputs or ["out"])));

  # The store paths something needs. Upstream's own systemd is left out: the
  # tree carries it at /usr, and `storeLinks` leads its store path there, so
  # that the overlay cannot be bypassed.
  closure = roots:
    pkgs.runCommand "store-paths" {} ''
      grep -vxF ${pristine} ${pkgs.closureInfo {rootPaths = roots ++ [pristine pkgs.stdenv.cc.cc.lib pkgs.acl];}}/store-paths >$out
    '';

  # libpam and libc look for modules in their own store path only.
  storeLinks = pkgs.runCommand "store-links" {} ''
    mkdir -p $out/$(basename ${pristine}) $out/$(basename ${pkgs.linux-pam})/lib/security $out/$(basename ${pkgs.glibc})/lib
    ln -s /usr $out/$(basename ${pristine})/usr
    for m in ${pristine}/usr/lib/security/*.so; do
      ln -s /usr/lib/security/$(basename $m) $out/$(basename ${pkgs.linux-pam})/lib/security/
    done
    for m in ${pristine}/usr/lib/libnss_*.so.2; do
      ln -s /usr/lib/$(basename $m) $out/$(basename ${pkgs.glibc})/lib/
    done
  '';

  # A merged /usr with systemd in it, as every distribution upstream tests on.
  base = ''
    mkdir -p $root/{dev,etc,nix/store,proc,root,run,sys,tmp,usr,var}
    chmod 1777 $root/tmp
    chmod 0700 $root/root
    chmod 0555 $root/proc $root/sys
    cp -r --no-preserve=ownership ${pristine}/usr ${pristine}/etc $root/
    chmod -R u+w $root/usr $root/etc
    ln -sfn bin $root/usr/sbin
    ln -sfn lib $root/usr/lib64
    for dir in bin lib; do ln -s usr/$dir $root/$dir; done
    ln -s usr/bin $root/sbin
    ln -s usr/lib $root/lib64
    ${lib.optionalString (overlay != null) ''
      for bin in ${overlay}/bin/*; do
        name=$(basename $bin)
        for dir in bin lib/systemd lib/systemd/system-generators lib/systemd/user-generators lib/systemd/system-environment-generators lib/systemd/user-environment-generators lib/systemd/tests/unit-tests/manual; do
          if [ -e $root/usr/$dir/$name ] && [ ! -L $root/usr/$dir/$name ]; then
            cp -L --remove-destination $bin $root/usr/$dir/$name
          fi
        done
      done
      for m in ${overlay}/lib/security/*.so; do
        cp -L --remove-destination $m $root/usr/lib/security/
      done
      # Our service manager must not fall back to upstream's executor.
      if [ -e ${overlay}/bin/systemd ]; then
        rm -f $root/usr/lib/systemd/systemd-executor
      fi
    ''}
    ln -sfn ../lib/systemd/systemd $root/usr/bin/init
  '';

  # Install packages the way a distribution would: programs and libraries go
  # into /usr and work without /nix/store, since many tests build a small root
  # out of /usr alone. The store remains for the paths compiled into them.
  install = tools: ''
    while read -r pkg; do
      for lib in $pkg/lib/*.so $pkg/lib/*.so.*; do
        [ -e $root/usr/lib/$(basename $lib) ] || cp -L --no-preserve=ownership $lib $root/usr/lib/
      done
    done <${closure tools}
    for pkg in ${toString tools}; do
      for dir in $pkg/bin $pkg/sbin; do
        for bin in $dir/*; do
          [ -e $root/usr/bin/$(basename $bin) ] || cp --no-dereference --no-preserve=ownership $bin $root/usr/bin/
        done
      done
      for dir in lib/udev/rules.d etc/udev/rules.d lib/tmpfiles.d lib/sysusers.d share/polkit-1/actions share/polkit-1/rules.d lib/modules-load.d; do
        case $dir in etc/*) to=usr/lib/udev/rules.d ;; *) to=usr/$dir ;; esac
        for f in $pkg/$dir/*; do
          mkdir -p $root/$to
          [ -e $root/$to/$(basename $f) ] || cp -L --no-preserve=mode $f $root/$to/
        done
      done
    done
    # Units come with store paths in them.
    for pkg in ${toString tools}; do
      for unit in $pkg/{lib,etc}/systemd/system/*.*; do
        name=$(basename $unit)
        [ -f $unit ] && [ ! -e $root/usr/lib/systemd/system/$name ] || continue
        sed -E 's,/nix/store/[^/ ]+/s?bin/,/usr/bin/,g' $unit >$root/usr/lib/systemd/system/$name
      done
    done
    # Links that lead out of the package.
    find $root/usr/bin -type l -lname '/nix/store/*' | while read -r link; do
      if [ -f $link ]; then
        cp -L --remove-destination --no-preserve=ownership $(readlink -f $link) $link
      fi
    done
    chmod -R u+w $root/usr/bin $root/usr/lib
    # `sh` must be bash, as upstream's units assume.
    ln -sfn bash $root/usr/bin/sh
  '';

  # Make programs find their interpreter and libraries below /usr.
  relocate = ''
    find $root/usr/bin $root/usr/lib -xdev -type f \( -perm -u+x -o -name '*.so*' \) -print0 |
      xargs -0 -P $NIX_BUILD_CORES -n 16 bash ${pkgs.writeText "relocate.sh" ''
      for f; do
        case $(basename "$f") in
          ld-linux*|libc.so*|libc-*) continue ;;
        esac
        read -r -n 4 magic <"$f" 2>/dev/null || true
        if [ "$magic" = $'\x7fELF' ]; then
          rpath=/usr/lib/systemd:/usr/lib
          if patchelf --print-interpreter "$f" >/dev/null 2>&1; then
            patchelf --set-interpreter /usr/lib/ld-linux-x86-64.so.2 --set-rpath $rpath "$f"
          else
            patchelf --set-rpath $rpath "$f" 2>/dev/null || true
          fi
        elif [ "''${magic:0:2}" = '#!' ]; then
          sed -i -e '1s,^#! */nix/store/[^ ]*/bin/\([^/ ]*\),#!/usr/bin/\1,' "$f"
        fi
      done
    ''}
  '';

  osRelease = pkgs.writeText "os-release" ''
    NAME="systemd test image"
    ID=systemd-test
    ID_LIKE=arch
    VERSION_ID=${pristine.version}
    PRETTY_NAME="systemd test image"
    HOME_URL="https://systemd.io/"
  '';
}
