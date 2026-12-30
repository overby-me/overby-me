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
}
