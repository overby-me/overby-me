# Shell fragments that lay out a distribution-style root in $root. The system
# image, the initrd and the small containers are all made from them.
{
  pkgs,
  # What goes into it: upstream's, from ./systemd.nix, or ours in the same
  # layout.
  systemd,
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

  # As distributions build it. nixpkgs leaves out the weak hashes.
  libxcrypt = (pkgs.libxcrypt.override {enableHashes = "strong,glibc";}).overrideAttrs (old: {
    configureFlags = old.configureFlags ++ ["--enable-obsolete-api=no"];
  });

  # Loads token plugins from where systemd installs them. nixpkgs patches it to
  # search the library path instead.
  cryptsetup = pkgs.cryptsetup.overrideAttrs (old: {
    patches = builtins.filter (p: baseNameOf (toString p) != "relative-token-path.patch") old.patches;
    doCheck = false;
    configureFlags = old.configureFlags ++ ["--with-luks2-external-tokens-path=/usr/lib/cryptsetup"];
    installFlags = ["EXTERNAL_LUKS2_TOKENS_PATH=${placeholder "out"}/lib/cryptsetup"];
  });

  # Finds its configuration and openssl(1) in an initrd without /nix/store too.
  swtpm = pkgs.swtpm.overrideAttrs (old: {
    postPatch =
      old.postPatch
      + ''
        substituteInPlace src/swtpm_localca/swtpm_localca.c --replace-fail '"${lib.getExe pkgs.openssl}"' '"openssl"'
      '';
    configureFlags = old.configureFlags ++ ["--sysconfdir=/etc"];
    installFlags = ["sysconfdir=${placeholder "out"}/etc"];
    postFixup = "";
    doCheck = false;
  });

  # Every output that can hold programs or configuration.
  runtimeOutputs =
    lib.concatMap (pkg:
      map (o: pkg.${o}) (lib.subtractLists ["dev" "devdoc" "doc" "man" "info" "debug" "static" "python"] (pkg.outputs or ["out"])));

  # The store paths something needs. systemd itself is left out: the tree
  # carries it at /usr, and `store` leads its store path there, so that nothing
  # bypasses what a test does to it.
  closure = roots:
    pkgs.runCommand "store-paths" {} ''
      grep -vxF ${systemd} ${pkgs.closureInfo {rootPaths = roots ++ [pkgs.stdenv.cc.cc.lib];}}/store-paths >$out
    '';

  # The usual directories, with a merged /usr as on every distribution upstream
  # tests on.
  skeleton = ''
    mkdir -p $root/{dev,etc,home,mnt,opt,proc,root,run,srv,sys,tmp,usr/{bin,lib},var/{cache,lib,log,tmp}}
    chmod 1777 $root/tmp $root/var/tmp
    chmod 0700 $root/root
    chmod 0555 $root/proc $root/sys
    ln -s bin $root/usr/sbin
    ln -s lib $root/usr/lib64
    for dir in bin lib; do ln -s usr/$dir $root/$dir; done
    ln -s usr/bin $root/sbin
    ln -s usr/lib $root/lib64
    # From mkosi. PID 1 sets the clock back if it is 15 years ahead of this file
    # and of the time systemd was built, which is 1980 for Nix.
    touch $root/usr/lib/clock-epoch
  '';

  # The skeleton with systemd in it.
  base = ''
    ${skeleton}
    cp -r --no-preserve=ownership ${systemd}/usr ${systemd}/etc $root/
    chmod -R u+w $root/usr $root/etc
    ln -sfn ../lib/systemd/systemd $root/usr/bin/init
  '';

  # Install packages the way a distribution would: programs and libraries go
  # into /usr and work without /nix/store, since many tests build a small root
  # out of /usr alone. The first package to bring a file wins. `roots` are the
  # packages whose libraries, including those they depend on, have to be there.
  install = tools: roots: ''
    while read -r pkg; do
      for lib in $pkg/lib/*.so $pkg/lib/*.so.* $pkg/lib/swtpm/*.so.*; do
        to=$root/usr/lib/$(basename $lib)
        if [ -e $to ] || [ -L $to ]; then continue; fi
        case $(readlink $lib) in
          "" | */*) cp -L --no-preserve=ownership $lib $to ;;
          *) cp -P --no-preserve=ownership $lib $to ;;
        esac
      done
    done < <(printf '%s\n' ${toString ([libxcrypt] ++ tools)}; cat ${closure roots})
    # Units and rules come with store paths in them.
    unstore='s,(/nix/store/[^/ ]+|/run/current-system/(sw|systemd))/s?bin/,/usr/bin/,g'
    for pkg in ${toString tools}; do
      for dir in $pkg/bin $pkg/sbin; do
        for bin in $dir/* $dir/.*-wrapped; do
          [ -e $root/usr/bin/$(basename $bin) ] || cp --no-dereference --no-preserve=ownership $bin $root/usr/bin/
        done
      done
      for dir in lib/udev/rules.d etc/udev/rules.d lib/tmpfiles.d lib/sysusers.d share/polkit-1/actions share/polkit-1/rules.d lib/modules-load.d; do
        case $dir in etc/*) to=usr/lib/udev/rules.d ;; *) to=usr/$dir ;; esac
        for f in $pkg/$dir/*; do
          mkdir -p $root/$to
          [ -e $root/$to/$(basename $f) ] || sed -E "$unstore" $f >$root/$to/$(basename $f)
        done
      done
      for f in $pkg/etc/swtpm*; do
        sed -E "$unstore" $f >$root/etc/$(basename $f)
      done
      # stdbuf looks for it next to itself first.
      for f in $pkg/libexec/coreutils/libstdbuf.so*; do
        cp --no-preserve=ownership $f $root/usr/bin/
      done
      # Helpers that rules call by name.
      for f in $pkg/lib/udev/*; do
        if [ -f $f ]; then cp --no-preserve=ownership $f $root/usr/lib/udev/; fi
      done
      for unit in $pkg/{lib,etc}/systemd/system/*.*; do
        name=$(basename $unit)
        [ -f $unit ] && [ ! -e $root/usr/lib/systemd/system/$name ] || continue
        mkdir -p $root/usr/lib/systemd/system
        sed -E "$unstore" $unit >$root/usr/lib/systemd/system/$name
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

  # Make programs find their interpreter, libraries and each other below /usr.
  relocate = ''
    export root
    find $root/usr/bin $root/usr/lib -xdev -type f \( -perm -u+x -o -name '*.so*' \) -print0 |
      xargs -0 -P $NIX_BUILD_CORES -n 16 bash ${pkgs.writeText "relocate.sh" ''
      ld=/usr/lib/ld-linux-x86-64.so.2
      # The ELF specification wants PT_INTERP before all segments, and systemd
      # relies on it, but nixpkgs' patchelf has sorted the headers by address.
      interp_first() {
        local n i table
        n=$(od -An -tu2 -j 56 -N 2 "$1")
        i=$(od -An -v -tu4 -w56 -j 64 -N $((56 * n)) "$1" | awk '$1 == 3 { print NR - 1 }')
        [ "''${i:-0}" -gt 1 ] || return 0
        table=$(mktemp)
        dd if="$1" of="$table" bs=8 skip=8 count=$((7 * n)) status=none
        for part in "0 1" "$i 1" "1 $((i - 1))" "$((i + 1)) $((n - i - 1))"; do
          dd if="$table" bs=56 skip=''${part% *} count=''${part#* } status=none
        done | dd of="$1" bs=8 seek=8 conv=notrunc iflag=fullblock status=none
        rm "$table"
      }
      for f; do
        case $(basename "$f") in
          ld-linux*|libc.so*|libc-*) continue ;;
        esac
        read -r -n 4 magic <"$f" 2>/dev/null || true
        if [ "$magic" = $'\x7fELF' ]; then
          old=$(patchelf --print-interpreter "$f" 2>/dev/null)
          rpath=/usr/lib/systemd:/usr/lib
          # In our package upstream's tests have upstream's libraries there. Some
          # of the tests are ours, and need ours.
          case $(patchelf --print-rpath "$f" 2>/dev/null) in
            */lib/systemd/tests/lib | */lib/systemd/tests/lib:*) rpath=/usr/lib/systemd/tests/lib:$rpath ;;
          esac
          patchelf --set-rpath $rpath "$f" 2>/dev/null
          # The path is shorter than the old one, so there is no need for
          # patchelf to rearrange the file.
          if [ "''${old:0:11}" = /nix/store/ ]; then
            offset=$(LC_ALL=C grep -obUaF -m 1 "$old" "$f" | head -n 1 | cut -d : -f 1)
            { printf %s $ld; head -c $((''${#old} - ''${#ld})) /dev/zero; } |
              dd of="$f" bs=1 seek=$offset conv=notrunc status=none || exit 255
          fi
          interp_first "$f"
        elif [ "''${magic:0:2}" = '#!' ]; then
          grep -oE '/nix/store/[^/ ]+/s?bin/[][A-Za-z0-9._-]+' "$f" | sort -u | while read -r path; do
            to=/usr/bin/$(basename "$path")
            if [ -e "$root$to" ]; then sed -i "s,$path\\b,$to,g" "$f"; fi
          done
        fi
      done
    ''}
    ${checkLibraries}
  '';

  # A program that does not start is easy to miss: TEST-02-UNITTESTS takes such
  # a test for one that skips itself.
  checkLibraries = ''
    find $root/usr/bin $root/usr/lib -xdev -type f \( -perm -u+x -o -name '*.so*' \) -print0 |
      xargs -0 -P $NIX_BUILD_CORES -n 16 bash ${pkgs.writeText "check-libraries.sh" ''
      readelf=${pkgs.binutils-unwrapped}/bin/readelf
      # There are two libraries of the name libsystemd-shared, and only
      # upstream's gives its symbols a version.
      whose() { if $readelf -VW "$1" | grep -q SD_SHARED; then echo upstream; else echo ours; fi; }
      status=0
      for f; do
        dynamic=$($readelf -dW "$f" 2>/dev/null) || continue
        IFS=: read -ra dirs < <(sed -nE 's/.*\(RUNPATH\).*\[(.*)\]/\1/p' <<<"$dynamic")
        for lib in $(sed -nE 's/.*\(NEEDED\).*\[(.*)\]/\1/p' <<<"$dynamic"); do
          case $lib in ld-linux*) continue ;; esac
          found=
          for dir in "''${dirs[@]}"; do
            if [ -e "$root$dir/$lib" ]; then found=$root$dir/$lib; break; fi
          done
          if [ -z "$found" ]; then
            echo "''${f#$root}: $lib is not in its RUNPATH"
            status=1
          elif [[ $lib = libsystemd-shared-* && $(whose "$f") != "$(whose "$found")" ]]; then
            echo "''${f#$root}: gets the wrong $lib, ''${found#$root}"
            status=1
          fi
        done
      done
      exit $status
    ''}
  '';

  # The store below $root, for the paths compiled into programs.
  store = roots: ''
    mkdir -p $root/nix/store/$(basename ${systemd})
    xargs -a ${closure roots} cp -a --no-preserve=ownership -t $root/nix/store
    ln -s /usr $root/nix/store/$(basename ${systemd})/usr
    # libpam and libc look for modules in their own store path only.
    pam=$root/nix/store/$(basename ${pkgs.linux-pam})/lib/security
    libc=$root/nix/store/$(basename ${pkgs.glibc})/lib
    chmod u+w $pam $libc
    for m in ${systemd}/usr/lib/security/*.so; do ln -s /usr/lib/security/$(basename $m) $pam/; done
    # Ours looks where a distribution has them.
    for m in ${pkgs.linux-pam}/lib/security/*.so; do ln -s $m $root/usr/lib/security/; done
    for m in ${systemd}/usr/lib/libnss_*.so.2; do ln -s /usr/lib/$(basename $m) $libc/; done
    chmod u-w $pam $libc
  '';

  osRelease = pkgs.writeText "os-release" ''
    NAME="systemd test image"
    ID=systemd-test
    ID_LIKE=arch
    VERSION_ID=${systemd.version}
    PRETTY_NAME="systemd test image"
    HOME_URL="https://systemd.io/"
  '';
}
