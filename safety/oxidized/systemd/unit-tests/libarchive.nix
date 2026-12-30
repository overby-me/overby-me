# libarchive's own tests of what writes 7z and ISO 9660, for crates/sd-archive/tests/upstream_writers.rs. Its build system links them with the objects of
# the library. Here they get the library that is installed, before which ours can be loaded.
{pkgs}:
pkgs.libarchive.overrideAttrs (old: {
  pname = "libarchive-tests";
  outputs = ["out"];
  buildInputs = old.buildInputs ++ [pkgs.libarchive];
  buildPhase = ''
    runHook preBuild
    tests=$(echo libarchive/test/test_write_format_{7zip,iso9660}*.c)
    grep -h '^DEFINE_TEST(' $tests >list.h
    mkdir -p $out/bin
    # One test wants a function that is not for others.
    $CC -DHAVE_CONFIG_H -I. -Ilibarchive -Ilibarchive/test -Itest_utils -w -O1 -o $out/bin/libarchive_test \
      test_utils/test_main.c test_utils/test_utils.c libarchive/test/read_open_memory.c $tests \
      -L${pkgs.lib.getLib pkgs.libarchive}/lib -larchive -lacl -Wl,--unresolved-symbols=ignore-in-object-files
    runHook postBuild
  '';
  installPhase = "true";
  postInstall = "";
  preFixup = "";
  doCheck = false;
})
