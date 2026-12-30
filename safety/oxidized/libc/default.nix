_: {
  # `lib/libc.a`, for `-L native=`.
  packages.default = {callPackage, ...}: callPackage ./package {};

  # The same calls with glibc and with ours.
  checks.compare = {callPackage, ...}: callPackage ./package/compare.nix {};

  # The tests of others: those of Rust for its own library, and four suites for C libraries in a virtual machine. A quarter of an hour each.
  checks.rust = {callPackage, ...}: callPackage ./package/rust-tests.nix {};
  checks.upstream = {callPackage, ...}: callPackage ./package/upstream-tests.nix {};
}
