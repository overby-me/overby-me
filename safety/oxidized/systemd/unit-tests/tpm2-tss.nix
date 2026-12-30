# tpm2-tss' own tests for crates/sd-tpm2/tests/upstream.rs. The sources of the tests are unchanged, but the programs load `libtss2-esys.so.0` and others,
# which are those in lib/, or ours. A function that is not there ends the case that calls it, as they are bound late.
{pkgs}:
pkgs.tpm2-tss.overrideAttrs (old: {
  pname = "tpm2-tss-tests";
  outputs = ["out"];
  # The tests are built with this and not run, which is what the runner does.
  doInstallCheck = false;
  buildInputs = old.buildInputs ++ [pkgs.cmocka];
  nativeBuildInputs = old.nativeBuildInputs ++ (with pkgs; [iproute2 openssl swtpm which]);
  configureFlags = old.configureFlags ++ ["--enable-unit" "--enable-integration" "--disable-doxygen-doc"];
  hardeningDisable = ["bindnow" "relro"];
  postPatch =
    old.postPatch
    + ''
      substituteInPlace configure.ac --replace-fail "-Wl,-z,now" "-Wl,-z,lazy"
      # Some tests look at the objects of a context through private functions, and have their own copy of those. Now they get them from the library.
      sed -i -e '/^ .*src\/tss2-esys\/esys_\(iutil\|crypto\)\.c \\$/d' \
        -e '/^ESYS_SRC_UTIL_CRYPTO_SRC =/,/^$/c ESYS_SRC_UTIL_CRYPTO_SRC =\n' Makefile-test.am
      sed -i 's/^    local:/        esys_*;\n        iesys_*;\n&/' lib/tss2-esys.map
    '';
  postBuild = "make -j $NIX_BUILD_CORES check TESTS=";
  # cmocka runs all cases of a program if the program does not say otherwise.
  postInstall =
    old.postInstall
    + ''
      cat >filter.c <<EOF
      #include <stdlib.h>
      void cmocka_set_test_filter(const char *);
      __attribute__((constructor)) static void filter(void) {
          const char *pattern = getenv("CMOCKA_TEST_FILTER");
          if (pattern)
              cmocka_set_test_filter(pattern);
      }
      EOF
      $CC -shared -fPIC -o $out/lib/filter.so filter.c -lcmocka
      mkdir $out/tests
      for kind in unit integration; do
        for program in $(find test/$kind -maxdepth 1 -type f -executable ! -name '*.*o*' ! -name '*.sh'); do
          ./libtool --mode=install install -m 755 $program $out/tests/
        done
      done
    '';
})
