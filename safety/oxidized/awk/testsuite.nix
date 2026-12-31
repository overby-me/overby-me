# Run a single test from the official GNU gawk test suite against oxidized-awk.
#
# Compares oxidized-awk output against reference gawk output (both running in the
# same sandbox), avoiding false failures from .ok files generated on
# different systems.
#
# Run with: nix build .#checks.x86_64-linux.oxidized-awk-test-{name}
# Example:  nix build .#checks.x86_64-linux.oxidized-awk-test-substr
{
  pkgs,
  name,
}: let
  # NEED_LOCALE_EN of upstream's Makefile, and the tests that it starts in this locale by themselves.
  inEnglish = pkgs.lib.splitString " " (pkgs.lib.concatStringsSep " " [
    "backbigs1 backsmalls1 backsmalls2 case-check charasbytes commas concat4 dfamb1 greek-equiv greek-utf"
    "gsubnulli18n ignrcas2 lc_num1 mbfw1 mbprintf1 mbprintf3 mbprintf4 mbprintf5 mbstr1 mbstr2 mtchi18n2"
    "posix-inf posix_compare printhuge reint2 rri1 rtlenmb subamp subi18n unicode1 wideidx wideidx2"
    "widesub widesub2 widesub3 widesub4"
  ]);
in
  pkgs.runCommand "oxidized-awk-test-${name}" {
    nativeBuildInputs = [pkgs.oxidized-awk-dev pkgs.gawk pkgs.coreutils pkgs.diffutils pkgs.gnused pkgs.gnugrep];
    gawkSrc = pkgs.gawk.src;
  } ''
    # Extract the test suite
    tar xf $gawkSrc
    GAWK_SRC=$(echo gawk-*)

    cd "$GAWK_SRC/test"

    export TMPDIR="$(mktemp -d)"
    export LOCALE_ARCHIVE=${pkgs.glibcLocales}/lib/locale/locale-archive
    export LC_ALL=${
      if builtins.elem name inEnglish
      then "en_US.UTF-8"
      else "C"
    }

    echo "Running gawk test: ${name}"

    # Determine if an input file exists for this test
    INPUT_ARGS=""
    if [ -f "./${name}.in" ]; then
      INPUT_ARGS="< ./${name}.in"
    fi

    # Run with reference gawk
    eval timeout 60 "${pkgs.gawk}/bin/gawk" -f "./${name}.awk" $INPUT_ARGS > "$TMPDIR/expected" 2>&1 || true

    # Run with oxidized-awk
    eval timeout 60 "${pkgs.oxidized-awk-dev}/bin/awk" -f "./${name}.awk" $INPUT_ARGS > "$TMPDIR/actual" 2>&1 || true

    # Normalize binary paths so /nix/store/... differences don't cause false failures
    REF_GAWK="${pkgs.gawk}/bin/gawk"
    TEST_AWK="${pkgs.oxidized-awk-dev}/bin/awk"
    sed -i "s|$REF_GAWK|awk|g" "$TMPDIR/expected"
    sed -i "s|$TEST_AWK|awk|g" "$TMPDIR/actual"

    # Normalize any remaining nix store paths
    sed -i -E 's|/nix/store/[a-z0-9]{32}-[^/]+|NIXPATH|g' "$TMPDIR/expected" "$TMPDIR/actual"

    # Normalize error message prefixes: "gawk:" → "awk:" and strip source locations
    sed -i 's|^gawk: |awk: |g' "$TMPDIR/expected"
    sed -i -E 's|^awk: \./[^:]+:[0-9]+: |awk: |g' "$TMPDIR/expected" "$TMPDIR/actual"

    # Normalize ARGV[0] differences: gawk reports "gawk" (4), we report "awk" (3)
    sed -i 's|ARGV\[0\] is 4|ARGV[0] is 3|g' "$TMPDIR/expected"

    # Compare
    if diff --text "$TMPDIR/actual" "$TMPDIR/expected"; then
      touch $out
    else
      exit 1
    fi
  ''
