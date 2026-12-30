# The tests of libarchive, libxkbcommon, cracklib, libxcrypt, libidn2 and elfutils, for the crates that stand in for them. libpwquality has none. Nobody reads the
# sources of cracklib's, libidn2's and elfutils': these are not under the LGPL 2.1 or a later version.
{pkgs}: {
  # libarchive's tests. Its build puts the library into the program with them. Here it is a library of its own, with the private functions that some
  # tests call, so that another one can be loaded before it. Some tests set other locales.
  libarchive = pkgs.libarchive.overrideAttrs {
    pname = "libarchive-tests";
    outputs = ["out"];
    separateDebugInfo = false;
    # Nothing is left out, unlike in nixpkgs.
    postPatch = "substituteInPlace Makefile.am --replace-fail /bin/pwd $(type -P pwd)";
    doCheck = false;
    buildPhase = ''
      make -j$NIX_BUILD_CORES CFLAGS="-O2 -fPIC -fvisibility=default" libarchive/test/list.h libarchive_test
    '';
    installPhase = ''
      mkdir -p $out/bin $out/lib
      libraries=$(sed -n 's/^LIBS = //p' Makefile)
      $CC -shared -o $out/lib/libarchive.so.13 -Wl,-soname,libarchive.so.13 -Wl,-Bsymbolic libarchive/test-*.o $libraries
      # Many tests open their archives with functions of this file.
      memory=$(ls libarchive/test/*read_open_memory.o)
      $CC -shared -o $out/lib/libread_open_memory.so -Wl,-soname,libread_open_memory.so $memory
      rm $memory
      $CC -o $out/bin/libarchive_test -Wl,-rpath,$out/lib libarchive/test/*.o test_utils/*.o $out/lib/libread_open_memory.so \
        $out/lib/libarchive.so.13 $libraries
      cp -r libarchive/test $out/files
      chmod -R u+w $out/files
      find $out/files -type f -not -name '*.uu' -delete
      ln -s ${pkgs.glibcLocales}/lib/locale $out/locale
    '';
    postInstall = "";
    postFixup = "";
    dontFixup = true;
  };

  # libxkbcommon's test programs, and the library with all functions that they are linked with.
  libxkbcommon = pkgs.libxkbcommon.overrideAttrs (old: {
    pname = "libxkbcommon-tests";
    outputs = ["out"];
    separateDebugInfo = false;
    mesonFlags = [
      "-Denable-wayland=false"
      "-Denable-x11=false"
      "-Denable-docs=false"
      "-Denable-xkbregistry=false"
      "-Denable-bash-completion=false"
      "-Denable-tools=false"
      # As ours
      "-Dxkb-config-root=/usr/share/xkeyboard-config-2"
      "-Dxkb-config-extra-path=/etc/xkb"
      "-Dxkb-config-versioned-extensions-path=/usr/share/xkeyboard-config-2.d"
      "-Dxkb-config-unversioned-extensions-path=/usr/share/xkeyboard-config.d"
    ];
    nativeBuildInputs = old.nativeBuildInputs ++ [(pkgs.python3.withPackages (p: [p.jinja2]))];
    postPatch =
      (old.postPatch or "")
      + ''
        patchShebangs scripts
        substituteInPlace meson.build --replace-fail "if XKB_LEGACY_ROOT == '''" "XKB_LEGACY_ROOT = '/usr/share/X11/xkb'
        if XKB_LEGACY_ROOT == '''"
        substituteInPlace meson.build --replace-fail "test_configh_data.set_quoted('TEST_XKB_CONFIG_ROOT', meson.current_source_dir()/'test'/'data')" "test_configh_data.set_quoted('TEST_XKB_CONFIG_ROOT', '$out/test/data')"
      '';
    doCheck = false;
    ninjaFlags = ["all"];
    installPhase = ''
      mkdir -p $out/tests $out/lib
      cp -r ../test $out/test
      cp libxkbcommon-test-internal.so $out/lib/
      find . -maxdepth 1 -type f \( -name 'test-*' -o -name 'extensions-*' \) -perm -u+x -exec cp -t $out/tests {} +
      for t in $out/tests/*; do patchelf --set-rpath $out/lib:$(patchelf --print-rpath $t) $t; done
    '';
    postInstall = "";
    postFixup = "";
    dontFixup = true;
  });

  # cracklib's own test programs, the dictionaries that they use, and its words. `make check` has two scripts that are made at that time, whose
  # commands are in crates/sd-pwquality/tests/upstream.rs. Nobody reads the sources, which are under version 2.1 of the LGPL only.
  cracklib = pkgs.cracklib.overrideAttrs {
    pname = "cracklib-tests";
    outputs = ["out"];
    separateDebugInfo = false;
    doCheck = false;
    doInstallCheck = false;
    installPhase = ''
      make check
      mkdir -p $out/tests $out/lib
      cp -P lib/.libs/libcrack.so* $out/lib/
      for t in testlib testnum teststr; do
        program=util/.libs/$t
        [ -e $program ] || program=util/$t
        install -m 755 $program $out/tests/$t
        patchelf --set-rpath $out/lib:$(patchelf --print-rpath $program) $out/tests/$t
      done
      cp util/{testdict,baddict}.* test-data $out/tests/
      cp dicts/cracklib-small $out/tests/words
    '';
    postInstall = "";
    postFixup = "";
  };

  # libxcrypt's tests, linked with a library that also has its private functions, and only with the methods that sd-crypt-hash knows.
  libxcrypt = pkgs.libxcrypt.overrideAttrs {
    pname = "libxcrypt-tests";
    outputs = ["out"];
    configureFlags = [
      "--enable-hashes=yescrypt,gost_yescrypt,sm3_yescrypt,scrypt,bcrypt,bcrypt_y,bcrypt_a,bcrypt_x,sha512crypt,sm3crypt,sha256crypt,md5crypt"
      "--enable-obsolete-api=no"
      "--disable-failure-tokens"
      "--disable-werror"
    ];
    doCheck = false;
    separateDebugInfo = false;
    postBuild = "make -j$NIX_BUILD_CORES check TESTS=";
    installPhase = ''
      mkdir -p $out/tests $out/lib
      # The versions of the functions, without hiding the others.
      sed '/local:/,/;/d' $(find . -name libcrypt.map | head -n 1) >all.map
      $CC -shared -o $out/lib/libcrypt.so.1 -Wl,-soname,libcrypt.so.1 -Wl,--version-script=all.map $(find lib -path '*.libs/*.o')
      for t in $(find test -maxdepth 1 -name '*.o'); do
        name=$(basename $t .o)
        $CC -o $out/tests/$name $t -Wl,--unresolved-symbols=ignore-in-object-files $out/lib/libcrypt.so.1
      done
      cp test/ka-table.inc $out/tests/
    '';
    postInstall = "";
    postFixup = "";
    passthru = {};
  };

  # libidn2's test programs, linked with the library in lib/, so that another one can take its place. Nobody reads their sources: it is under
  # version 3 of the LGPL or version 2 of the GPL.
  libidn2 = (pkgs.callPackage (pkgs.path + "/pkgs/development/libraries/libidn2") {}).overrideAttrs (old: {
    pname = "libidn2-tests";
    outputs = ["out"];
    doCheck = false;
    separateDebugInfo = false;
    noAuditTmpdir = true;
    postBuild = "make -j$NIX_BUILD_CORES -C tests check TESTS= || true";
    env = (old.env or {}) // {NIX_CFLAGS_COMPILE = "-w";};
    installPhase = ''
      mkdir -p $out/tests $out/lib
      cp -P lib/.libs/libidn2.so* $out/lib/
      find tests -type f -perm -u+x -size +4k -not -name '*.sh' -exec cp -t $out/tests {} +
      find tests/.libs -type f -perm -u+x -exec cp -f -t $out/tests {} +
      find tests -maxdepth 1 -name '*.txt' -exec cp -t $out/tests {} +
    '';
    postInstall = "";
    postFixup = "";
    passthru = {};
  });

  # The files that elfutils' tests read, among them core files of many processors. Nobody reads the tests themselves: they are under version 3 of the GPL.
  elfutils = pkgs.runCommand "elfutils-tests" {} ''
    mkdir $out
    tar -xf ${pkgs.elfutils.src} -C $out --strip-components=2 --wildcards '*/tests/*.bz2'
    # Two of 4 GB each, for an index that is too large
    rm $out/*-cu-index-overflow.dwp.bz2
    bunzip2 $out/*.bz2
  '';
}
