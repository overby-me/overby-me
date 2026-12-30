# The tests of others that run on the library. Nothing of them is copied into this repository. See ../README.md#tests
{
  fetchFromGitHub,
  fetchurl,
  runCommand,
  picolibc,
  wasilibc,
}: {
  # The copy that wasi-libc pins. MIT.
  libc-test = fetchFromGitHub {
    owner = "bytecodealliance";
    repo = "libc-test";
    rev = "18e28496adee3d84fefdda6efcb9c5b8996a2398";
    hash = "sha256-uV3V76Qj+V1kcsAASMo8O5BUZRqPjgc/WBg2e2Jn8Lc=";
  };

  # GPL-2.0: it is built and run, and nothing else.
  open-posix =
    runCommand "open-posix-testsuite-20250930" {
      src = fetchurl {
        url = "https://github.com/linux-test-project/ltp/releases/download/20250930/ltp-full-20250930.tar.xz";
        hash = "sha256-BI+k1p3b6KlKoV2pvchXE6sHoKu8PeK4vdl1dkSu8eQ=";
      };
    } ''
      mkdir $out
      tar -xJf $src -C $out --strip-components=3 ltp-full-20250930/testcases/open_posix_testsuite
    '';

  # MIT and BSD, with the libc-testsuite that libc-test comes from, and newlib's tests.
  picolibc = picolibc.src;

  # MIT.
  wasi-libc = wasilibc.src;
}
