{
  lib,
  callPackage,
  nushell,
  oxidized-libc ? callPackage ./. {},
  procps,
  tzdata,
}:
oxidized-libc.overrideAttrs (old: {
  pname = "oxidized-libc-compare";
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [../Cargo.toml ../Cargo.lock ../src ../examples];
  };
  nativeBuildInputs = old.nativeBuildInputs ++ [nushell procps];
  env = removeAttrs old.env ["RUSTFLAGS"];
  buildPhase = ''
    TZDIR=${tzdata}/share/zoneinfo nu --no-config-file ${../tests/compare.nu} $PWD ${oxidized-libc}/lib --frozen
  '';
  installPhase = "touch $out";
})
