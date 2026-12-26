# The images and keys mkosi builds next to the main test image: the portable
# minimal_0 and minimal_1, the nspawn container template, the key device, and a
# software PKCS#11 token.
{
  pkgs,
  pristine,
}: let
  mkosi = "${pristine.src}/mkosi";
  # Containers never run our programs, only what upstream puts into them.
  tree = import ./tree.nix {
    inherit pkgs pristine;
    overlay = null;
  };

  # mkosi/mkosi.images/minimal-base and what Arch Linux pulls in with that.
  packages = tree.runtimeOutputs (with pkgs; [
    tree.bash
    coreutils
    gawk
    getent
    gnugrep
    gnused
    hostname
    iproute2
    libcap
    nmap
    socat
    util-linux
  ]);
in
  pkgs.runCommand "systemd-test-fixtures" {
    # Signing an image takes the unprivileged tools only, so all of this works
    # in the build sandbox.
    nativeBuildInputs = with pkgs; [
      cryptsetup
      e2fsprogs
      erofs-utils
      fakeroot
      gawk
      gnutls
      jq
      opensc
      openssl
      patchelf
      softhsm
      squashfsTools
    ];
    env.SOFTHSM_MODULE = "${pkgs.softhsm}/lib/softhsm/libsofthsm2.so";
  } ''
    mkdir -p $out/share

    openssl req -new -x509 -set_serial 1 -newkey rsa:2048 -nodes -days 36500 \
      -subj "/CN=mkosi of the systemd test image/" \
      -addext basicConstraints=critical,CA:TRUE \
      -keyout $out/share/mkosi.key -out $out/share/mkosi.crt 2>/dev/null

    # The part of the kernel command line that mkosi builds into the image.
    gawk '/^KernelCommandLine=/ { on = 1; next } on && !/^[ \t]/ { exit } on && !/^ *#/ { print $1 }' \
      ${mkosi}/mkosi.conf | paste -sd ' ' >$out/cmdline

    cat >build.sh <<'BUILD'
    set -eu
    shopt -s nullglob
    root=$1
    ${tree.skeleton}
    ${tree.install packages packages}
    cp -P ${pristine}/usr/lib/libsystemd.so.* $root/usr/lib/
    cp ${pristine}/usr/lib/systemd/tests/unit-tests/manual/test-fdstore $root/usr/bin/
    chmod -R u+w $root/usr
    ${tree.relocate}
    cp --no-preserve=mode ${tree.osRelease} $root/usr/lib/os-release
    ln -s ../usr/lib/os-release $root/etc/os-release
    printf 'root:x:0:0:root:/root:/bin/bash\nnobody:x:65534:65534:nobody:/:/usr/bin/nologin\n' >$root/etc/passwd
    printf 'root:x:0:\nnobody:x:65534:\n' >$root/etc/group
    echo uninitialized >$root/etc/machine-id
    cp -r --no-preserve=mode ${mkosi}/mkosi.images/minimal-base/mkosi.extra/. $root/
    BUILDDIR=/nonexistent BUILDROOT=$root bash ${mkosi}/mkosi.images/minimal-base/mkosi.postinst
    BUILD
    bash build.sh $out/template

    for n in 0 1; do
      image=${mkosi}/mkosi.images/minimal-$n
      cp -a $out/template root
      cp -r --no-preserve=mode $image/mkosi.extra/. root/
      BUILDROOT=$PWD/root bash $image/mkosi.postinst

      SYSTEMD_REPART_OVERRIDE_FSTYPE=squashfs fakeroot ${pristine}/usr/bin/systemd-repart \
        --offline=true --empty=create --size=auto --dry-run=no --split=yes \
        --definitions=${pristine}/usr/lib/systemd/repart/definitions/portable.repart.d --copy-source=$PWD/root \
        --private-key=$out/share/mkosi.key --certificate=$out/share/mkosi.crt \
        --json=pretty minimal-$n.raw
      mv minimal-$n.root-x86-64.raw $out/share/minimal_$n.raw
      mv minimal-$n.root-x86-64-verity.raw $out/share/minimal_$n.verity
      mv minimal-$n.root-x86-64-verity-sig.raw $out/share/minimal_$n.verity.sig
      # The signature partition is JSON padded with NUL bytes.
      tr -d '\0' <$out/share/minimal_$n.verity.sig >sig.json
      jq --join-output .rootHash sig.json >$out/share/minimal_$n.roothash
      jq --join-output .signature sig.json | base64 --decode >$out/share/minimal_$n.roothash.p7s
      chmod -R u+w root
      rm -rf root minimal-$n.raw
    done

    # Unlocks the encrypted /var of TEST-24-CRYPTSETUP.
    cp -r --no-preserve=mode ${mkosi}/mkosi.credentials keydev
    fakeroot ${pristine}/usr/bin/systemd-repart --offline=true --empty=create --size=auto \
      --dry-run=no --root=$PWD/keydev --definitions=${mkosi}/keydev.repart $out/keydev.raw

    # setup_pkcs11_token() of mkosi/mkosi.postinst.chroot, but with certificates
    # that outlive a cache.
    sed 's/^expiration_days = .*/expiration_days = 36500/' ${mkosi}/template.cfg >template.cfg
    mkdir -p $out/tokens
    export SOFTHSM2_CONF=$PWD/softhsm2.conf GNUTLS_PIN=1234 GNUTLS_SO_PIN=12345678
    printf 'directories.tokendir = %s\nobjectstore.backend = file\n' $out/tokens >$SOFTHSM2_CONF
    softhsm2-util --init-token --free --label TestToken --pin $GNUTLS_PIN --so-pin $GNUTLS_SO_PIN
    token=(pkcs11-tool --module $SOFTHSM_MODULE --token-label TestToken --pin env:GNUTLS_PIN --so-pin env:GNUTLS_SO_PIN)
    for key in RSATestKey:RSA:2048:decrypt ECTestKey:EC:prime256v1:derive; do
      IFS=: read -r label type param usage <<<$key
      "''${token[@]}" --keypairgen --key-type $type:$param --label $label --usage-$usage
      certtool --provider $SOFTHSM_MODULE --generate-self-signed \
        --load-privkey="pkcs11:token=TestToken;object=$label;type=private" \
        --load-pubkey="pkcs11:token=TestToken;object=$label;type=public" \
        --template=template.cfg --outder --outfile=$label.crt
      "''${token[@]}" --write-object $label.crt --type cert --label $label
    done
  ''
