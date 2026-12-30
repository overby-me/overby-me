# The tests that C libraries have of their own, for our counterparts. What they need is compiled here, linked with the library itself:
# the tests put ours in its place at run time. Nobody reads the sources of libseccomp's, since they are under version 2.1 of the LGPL
# only.
{pkgs}: {
  acl = import ./acl.nix {inherit pkgs;};
  p11-kit = import ./p11-kit.nix {inherit pkgs;};
  tpm2-tss = import ./tpm2-tss.nix {inherit pkgs;};
  # Those in the sources of Linux
  libbpf = import ./libbpf.nix {inherit pkgs;};

  util-linux = import ./util-linux.nix {inherit pkgs;};

  inherit (import ./small-libraries.nix {inherit pkgs;}) libarchive libxkbcommon cracklib libxcrypt libidn2 elfutils;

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

  # Chains of certificates in one file, `limbo.json`, each with what has to become of it. Those of BetterTLS are among them.
  limbo = pkgs.fetchFromGitHub {
    owner = "C2SP";
    repo = "x509-limbo";
    rev = "2f39cd2649935536ee189d3bdac9fa3e46288543";
    hash = "sha256-KASh0pAFONwGUvWbWqtdQK6psy58xg2CwCA2tOWPxhs=";
  };

  # `runner.test` talks TLS with a program, `bssl_shim` is that program for BoringSSL itself. `handshaker` helps it.
  boringssl = pkgs.buildGoModule {
    pname = "boringssl-tests";
    inherit (pkgs.boringssl) version src;
    vendorHash = "sha256-tf1NJ1Xc8dIMq/lFnpmc+jEBK91+HTWn5QMFjkvkw+c=";
    # The tools of the others in there want more modules.
    postPatch = "find . -name '*.go' -not -path './ssl/test/runner/*' -not -path './util/testresult/*' -not -path './util/testconfig/*' -delete";
    buildPhase = "go test -c -o runner.test ./ssl/test/runner";
    doCheck = false;
    installPhase = ''
      mkdir -p $out/bin
      cp runner.test $out/bin/
      cp ${(pkgs.boringssl.override {withShared = false;}).overrideAttrs {
        pname = "boringssl-shim";
        outputs = ["out"];
        ninjaFlags = ["bssl_shim" "handshaker"];
        # nixpkgs says OFF otherwise, since there is no check.
        cmakeFlags = ["-DBUILD_TESTING=ON"];
        doCheck = false;
        installPhase = "install -D -t $out/bin $(find . -type f -name bssl_shim -o -type f -name handshaker)";
      }}/bin/* $out/bin/
    '';
  };

  # Scripts that ask a server for all kinds of things. They need the TLS of tlslite-ng, which needs python-ecdsa. That one is marked as
  # insecure since the time that a signature takes says something about the key (CVE-2024-23342). It only gets keys that are public here.
  tlsfuzzer = let
    fetch = repo: rev: hash:
      pkgs.fetchFromGitHub {
        owner = "tlsfuzzer";
        inherit repo rev hash;
      };
    scripts = fetch "tlsfuzzer" "51aad6e9ae42f5b045fa9b76129fe0746631784d" "sha256-QTJgP5+nRgRl9+JomZ4zwpVp0we42VO8j2OLsiOajCo=";
    tlslite = fetch "tlslite-ng" "7e95ea1a86c0d42d8d931ff14134d31f01ce1d76" "sha256-l0M/pR0RUF2e03dpLh/qL8no22/owGn0dgGTq/yV/Y4=";
    python = pkgs.python3.withPackages (packages: [
      (packages.ecdsa.overridePythonAttrs (old: {
        doCheck = false;
        meta = old.meta // {knownVulnerabilities = [];};
      }))
    ]);
  in
    pkgs.runCommand "tlsfuzzer-tests" {nativeBuildInputs = [pkgs.makeWrapper];} ''
      mkdir $out
      cp -r ${scripts}/scripts ${scripts}/tlsfuzzer ${tlslite}/tlslite $out/
      makeWrapper ${python}/bin/python3 $out/bin/python3 --set PYTHONPATH $out --set PYTHONDONTWRITEBYTECODE 1
    '';

  # What our tests read of OpenSSL's: vectors, and certificates with a list of what is wrong with them.
  openssl = pkgs.runCommand "openssl-tests" {} ''
    tar -xf ${pkgs.openssl_4_1.src} --strip-components=1 --wildcards '*/test/certs' '*/test/pkcs7_test.c' '*/test/recipes/25-test_verify.t' '*/test/recipes/30-test_evp_data'
    mv test $out
  '';
}
