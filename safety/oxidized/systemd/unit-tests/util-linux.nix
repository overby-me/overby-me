# util-linux' own tests for crates/sd-blkid, sd-fdisk and sd-basic, with the programs that they run. Scripts and programs are unchanged, but the
# programs look for their libraries in libs/ beside themselves, where a test puts those of util-linux from lib/, or ours. A function that is not there
# ends the program that calls it, as they are bound late.
{pkgs}:
pkgs.stdenv.mkDerivation {
  pname = "util-linux-tests";
  inherit (pkgs.util-linux) version src;
  nativeBuildInputs = with pkgs; [patchelf pkg-config];
  buildInputs = [pkgs.ncurses];
  hardeningDisable = ["all"];

  # Without versions of symbols, which ours do not have. Some programs for the tests want the static libraries.
  configureFlags = [
    "--disable-symvers"
    "--enable-static"
    "--disable-nls"
    "--disable-asciidoc"
    "--disable-liblastlog2"
    "--disable-makeinstall-chown"
    "--disable-makeinstall-setuid"
    "--without-python"
    "--without-systemd"
    "--without-udev"
  ];

  postPatch = "patchShebangs tools";

  # Otherwise programs would take their own functions of the same names from there.
  SOLIB_LDFLAGS = "-Wl,--exclude-libs,libcommon.a";

  # The second libfdisk has the driver for GUID partition tables from ./libfdisk.c, and with it that of sd-fdisk.
  buildPhase = ''
    runHook preBuild
    make -j $NIX_BUILD_CORES all
    make -j $NIX_BUILD_CORES check-programs
    mkdir -p $out/{bin,lib,lib-fdisk}
    cp -P .libs/lib*.so.* $out/lib/
    mv libfdisk/src/gpt.c libfdisk/src/gpt-original.c
    cp ${./libfdisk.c} libfdisk/src/gpt.c
    make -j $NIX_BUILD_CORES libfdisk.la
    cp -P .libs/libfdisk.so.* $out/lib-fdisk/
    runHook postBuild
  '';

  # Programs that are linked with the shared libraries have a script of libtool in their place.
  installPhase = ''
    runHook preInstall
    find . -maxdepth 1 -type f -perm -u+x ! -name '*.la' | while read -r file; do
      if [ -e ".libs/$file" ]; then file=.libs/$file; fi
      if [ "$(head -c 4 "$file" | tail -c 3)" = ELF ]; then cp "$file" $out/bin/; fi
    done
    mkdir $out/src
    cp -r tests $out/src/
    cp config.h $out/src/
    find $out/src -name '*.o' -delete
    # The old kind of path also counts for the libraries of libraries. In the environment it would reach mkfs and others.
    patchelf --force-rpath --set-rpath '$ORIGIN/libs:${pkgs.ncurses}/lib' $out/bin/*
    patchelf --remove-rpath $out/lib/*.*.* $out/lib-fdisk/*.*.*
    runHook postInstall
  '';

  dontFixup = true;
}
