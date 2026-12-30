# p11-kit's own tests for crates/sd-pkcs11/tests/upstream.rs. The sources of the tests are unchanged, but the programs load `libp11-kit.so.0`, which
# is p11-kit's in lib/, or ours. A function that is not there ends the case that calls it, as they are bound late.
{pkgs}:
pkgs.stdenv.mkDerivation {
  pname = "p11-kit-tests";
  inherit (pkgs.p11-kit) version src;
  nativeBuildInputs = with pkgs; [meson ninja pkg-config];
  buildInputs = [pkgs.libffi pkgs.libtasn1];
  hardeningDisable = ["all"];
  dontConfigure = true;

  # The tests have the paths of their files and modules compiled in, so they are built where they stay.
  buildPhase = ''
    runHook preBuild
    mkdir -p $out/{bin,lib,modules}
    cp -r . $out/src
    build=$out/build
    meson setup $build $out/src --prefix=$out/prefix --sysconfdir=$out/etc \
      -Dman=false -Dnls=false -Dgtk_doc=false -Dsystemd=disabled -Dtrust_module=disabled -Dtest=true
    ninja -C $build -j $NIX_BUILD_CORES
    common="$build/common/libp11-library.a $build/common/libp11-common.a"
    $CC -shared -o $out/lib/libp11-kit.so.0 -Wl,-soname,libp11-kit.so.0 \
      -Wl,--whole-archive $build/p11-kit/libp11-kit-testable.a -Wl,--no-whole-archive $common -lffi
    ln -s libp11-kit.so.0 $out/lib/libp11-kit.so

    # Variables cannot be bound late, so they are in the programs. Those of the library give way.
    cat >variables.c <<EOF
    #include <stdbool.h>
    bool p11_conf_force_user_config;
    unsigned long *p11_rpc_mechanisms_override_supported;
    EOF
    $CC -c variables.c
    for test in $build/p11-kit/test-*.p; do
      name=$(basename $test .p)
      $CC -o $out/bin/$name $test/*.o variables.o $build/common/libp11-test.a $common \
        -L$out/lib -lp11-kit -Wl,-z,lazy -Wl,--unresolved-symbols=ignore-all
    done
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    # What the configuration of the tests calls to run a module elsewhere: with \$DRIVER_HOST that program.
    for program in p11-kit p11-kit-remote; do
      [ ! -e $build/p11-kit/$program ] || mv $build/p11-kit/$program $build/p11-kit/$program.original
      cat >$build/p11-kit/$program <<EOF
    #!${pkgs.runtimeShell}
    [ -z "\$DRIVER_HOST" ] || exec "\$DRIVER_HOST" pkcs11 "\''${!#}"
    # That is p11-kit's, with its own library.
    unset LD_LIBRARY_PATH
    exec $build/p11-kit/$program.original "\$@"
    EOF
      chmod +x $build/p11-kit/$program
    done
    runHook postInstall
  '';
  dontFixup = true;
}
