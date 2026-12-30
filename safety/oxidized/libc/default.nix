_: {
  # `lib/libc.a`, for `-L native=`.
  packages.default = {callPackage, ...}: callPackage ./package {};

  # The same calls with glibc and with ours.
  checks.compare = {callPackage, ...}: callPackage ./package/compare.nix {};
}
