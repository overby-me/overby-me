# The tests that C libraries have of their own, for our counterparts. What they need is compiled here, linked with the library itself:
# the tests put ours in its place at run time. Nobody reads the sources of libseccomp's, since they are under version 2.1 of the LGPL
# only.
{pkgs}: {
  p11-kit = import ./p11-kit.nix {inherit pkgs;};
  tpm2-tss = import ./tpm2-tss.nix {inherit pkgs;};
  # Those in the sources of Linux
  libbpf = import ./libbpf.nix {inherit pkgs;};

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

  # Linux-PAM's tests, its modules, and its library where the build has put them. ASSERT_EQ() and the like do not call the functions in
  # $TESTS_LEAVE_OUT, so that a test of six functions says something about four.
  linux-pam = pkgs.linux-pam.overrideAttrs (old: {
    pname = "linux-pam-tests";
    outputs = ["out"];
    postPatch =
      old.postPatch
      + ''
        substituteInPlace libpam/include/test_assert.h \
          --replace-fail '__typeof__(expected_) e_' 'if (left_out(seen_str_)) break; __typeof__(expected_) e_' \
          --replace-fail '# include <stdlib.h>' '# include <stdlib.h>
        # include <string.h>
        static inline int left_out(const char *seen) {
          size_t n = strcspn(seen, " (");
          for (const char *p = getenv("TESTS_LEAVE_OUT"); p && *p; p += strcspn(p, " "), p += strspn(p, " "))
            if (strcspn(p, " ") == n && strncmp(p, seen, n) == 0)
              return 1;
          return 0;
        }'
      '';
    installPhase = ''
      find . -name '*.so*' -o -name 'tst-*' | grep -v -e '\.p$' -e '\.p/' | while read -r file; do
        install -D "$file" "$out/$file"
      done
      cp ../tests/confdir $out/tests/
    '';
    postInstall = "";
    dontFixup = true;
    outputChecks = {};
  });

  # The policy that libsepol's test-downgrade.c writes for each version.
  libsepol = pkgs.runCommand "libsepol-tests" {nativeBuildInputs = with pkgs; [checkpolicy];} ''
    mkdir $out
    tests=${pkgs.srcOnly pkgs.libsepol}/tests/policies
    checkpolicy -M $tests/test-cond/refpolicy-base.conf -o $out/policy.hi
  '';
}
