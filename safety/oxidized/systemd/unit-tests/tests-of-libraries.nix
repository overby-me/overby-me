# The tests that C libraries have of their own, for our counterparts. What they need is compiled here, linked with the library itself:
# the tests put ours in its place at run time. Nobody reads the sources of libseccomp's, since they are under version 2.1 of the LGPL
# only.
{pkgs}: {
  # Programs, the files that say what each has to do, and the library.
  libseccomp = pkgs.libseccomp.overrideAttrs {
    pname = "libseccomp-tests";
    outputs = ["out"];
    doCheck = false;
    postBuild = "make -C tests check-build";
    installPhase = ''
      mkdir -p $out/tests $out/lib
      cp -P src/.libs/libseccomp.so* $out/lib/
      cp tests/*.{tests,pfc,sh} $out/tests/
      for t in tests/*.tests; do
        name=$(basename $t .tests)
        $CC -o $out/tests/$name tests/$name.o $(find tests -name util.o | head -n 1) -L$out/lib -Wl,-rpath,$out/lib -lseccomp -lpthread
      done
    '';
    postInstall = "";
    postFixup = "";
  };

  # curl's build directory, with its test servers. The certificates in there are good for sixteen years.
  curl = pkgs.curl.overrideAttrs (old: {
    pname = "curl-tests";
    outputs = ["out"];
    nativeBuildInputs = old.nativeBuildInputs ++ [pkgs.openssl];
    doCheck = false;
    separateDebugInfo = false;
    postBuild = "make -C tests -j$NIX_BUILD_CORES";
    installPhase = ''
      find . -name '*.o' -delete
      mkdir $out
      cp -r tests src lib $out/
      # Not the scripts of libtool in their place.
      cp -P lib/.libs/libcurl.so* $out/lib/
      cp src/.libs/curl $out/src/
      cp tests/libtest/.libs/libtests $out/tests/libtest/
    '';
    postInstall = "";
    dontFixup = true;
  });
}
