# The images and keys mkosi builds next to the main test image: the portable
# minimal_0 and minimal_1, the nspawn container template, and the key device.
{
  pkgs,
  pristine,
}: let
  mkosi = "${pristine.src}/mkosi";

  # mkosi/mkosi.images/minimal-base
  packages = with pkgs; [bashNonInteractive coreutils gnugrep socat util-linux.bin util-linux.mount iproute2];
  closure = pkgs.closureInfo {rootPaths = packages ++ [pkgs.stdenv.cc.cc.lib];};

  # Signing an image takes the unprivileged tools only, so all of this works in
  # the build sandbox.
  buildInputs = with pkgs; [cryptsetup e2fsprogs erofs-utils fakeroot jq openssl squashfsTools binutils];
in
  pkgs.runCommand "systemd-test-fixtures" {nativeBuildInputs = buildInputs;} ''
    mkdir -p $out/share $out/template

    openssl req -new -x509 -set_serial 1 -newkey rsa:2048 -nodes -days 36500 \
      -subj "/CN=mkosi of the systemd test image/" \
      -addext basicConstraints=critical,CA:TRUE \
      -keyout $out/share/mkosi.key -out $out/share/mkosi.crt 2>/dev/null

    base=$out/template
    mkdir -p $base/{dev,etc,nix/store,proc,run,sys,tmp,usr/bin,usr/lib,usr/lib64,var/tmp,root}
    for dir in bin lib lib64; do ln -s usr/$dir $base/$dir; done
    ln -s bin $base/usr/sbin
    ln -s usr/bin $base/sbin
    xargs -a ${closure}/store-paths cp -a -t $base/nix/store
    for pkg in ${toString packages}; do
      for bin in $pkg/bin/*; do
        [ -e $base/usr/bin/$(basename $bin) ] || ln -s $bin $base/usr/bin/
      done
    done
    ln -sfn bash $base/usr/bin/sh
    printf 'ID=systemd-test\nNAME="systemd test container"\nVERSION_ID=1\n' >$base/usr/lib/os-release
    ln -s ../usr/lib/os-release $base/etc/os-release
    cp -r --no-preserve=mode ${mkosi}/mkosi.images/minimal-base/mkosi.extra/. $base/
    printf '#!/usr/bin/env bash\necho "Hello from dummy init, beautiful day, innit?"\nip link\n' >$base/usr/bin/init
    chmod +x $base/usr/bin/init
    cp ${pristine}/usr/lib/systemd/tests/unit-tests/manual/test-fdstore $base/usr/bin/

    for n in 0 1; do
      image=${mkosi}/mkosi.images/minimal-$n
      cp -a $base root
      chmod -R u+w root
      cp -r --no-preserve=mode $image/mkosi.extra/. root/
      BUILDROOT=$PWD/root bash $image/mkosi.postinst

      SYSTEMD_REPART_OVERRIDE_FSTYPE=squashfs fakeroot ${pristine}/usr/bin/systemd-repart \
        --offline=true --empty=create --size=auto --dry-run=no --split=yes \
        --definitions=${pristine}/usr/lib/systemd/repart/definitions/portable.repart.d --copy-source=$PWD/root \
        --private-key=$out/share/mkosi.key --certificate=$out/share/mkosi.crt \
        --json=pretty minimal-$n.raw
      ls
      mv minimal-$n.root-x86-64.raw $out/share/minimal_$n.raw
      mv minimal-$n.root-x86-64-verity.raw $out/share/minimal_$n.verity
      mv minimal-$n.root-x86-64-verity-sig.raw $out/share/minimal_$n.verity.sig
      # The signature partition is JSON padded with NUL bytes.
      tr -d '\0' <$out/share/minimal_$n.verity.sig >sig.json
      jq --join-output .rootHash sig.json >$out/share/minimal_$n.roothash
      jq --join-output .signature sig.json | base64 --decode >$out/share/minimal_$n.roothash.p7s
      rm -rf root minimal-$n.raw
    done

    # Unlocks the encrypted /var of TEST-24-CRYPTSETUP.
    cp -r --no-preserve=mode ${mkosi}/mkosi.credentials keydev
    fakeroot ${pristine}/usr/bin/systemd-repart --offline=true --empty=create --size=auto \
      --dry-run=no --root=$PWD/keydev --definitions=${mkosi}/keydev.repart $out/share/keydev.raw
  ''
